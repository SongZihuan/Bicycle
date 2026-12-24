//! Phone-facing public endpoints: health, repository manifest list and
//! model file downloads with HTTP Range support.

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::{
    control::access::api_keys::SCOPE_FILES, control::access::pairing::constant_time_eq,
    state::AppState,
};

/// Read buffer for streamed model files: large enough to keep a phone's
/// download saturated without holding a whole model in memory.
const FILE_STREAM_CHUNK: usize = 256 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/models", get(list_repo_models))
        .route("/model-logos/{id}", get(serve_model_logo))
        .route("/models/{id}/{file}", get(serve_model_file))
}

async fn healthz() -> &'static str {
    "ok"
}

/// Authorize the file server: the configured router token, or any paired
/// device token (phones download models with the token from pairing).
fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        // Open only while nothing is configured (development).
        return state.config.auth_token.is_none() && state.api_keys.allows_anonymous();
    };

    if let Some(expected) = &state.config.auth_token
        && constant_time_eq(token, expected)
    {
        return true;
    }
    // Client keys may also be granted the file scope.
    if state
        .api_keys
        .verify(token)
        .is_some_and(|principal| principal.allows(SCOPE_FILES))
    {
        return true;
    }
    let registry = state.registry.lock().expect("registry poisoned");
    registry
        .iter()
        .any(|device| constant_time_eq(token, &device.token))
}

/// The repository listing for phones and apps (same auth as model files).
///
/// Each entry carries the manifest fields, whether the PC has the file, the
/// router-relative download path and the external sources a phone can use
/// without the PC.
async fn list_repo_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let mut entries = state.repo.entries();
    for entry in &mut entries {
        if let Some(job) = state.downloads.get(&entry.manifest.id) {
            entry.download_state = job.state.as_str().to_owned();
            entry.download_error = job.error.unwrap_or_default();
            entry.pc_received_bytes = job.received_bytes;
        }
    }
    Json(serde_json::json!({ "models": entries })).into_response()
}

/// Serve a model's local logo image (a `logo` that is a file name).
///
/// Public on purpose: an `<img>` tag cannot send the bearer token, and a
/// logo is not sensitive. The manifest decides which file may be served.
async fn serve_model_logo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    // A file shipped with the model wins.
    match state.repo.resolve_logo(&id) {
        Ok(Some(path)) => {
            return match tokio::fs::read(&path).await {
                Ok(bytes) => (
                    [
                        (header::CONTENT_TYPE, logo_content_type(&path)),
                        (header::CACHE_CONTROL, "public, max-age=3600"),
                        // An SVG opened directly must not run scripts.
                        (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
                        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    ],
                    bytes,
                )
                    .into_response(),
                Err(err) => internal_text(err),
            };
        }
        Ok(None) => {}
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
    }

    // Otherwise the builtin family mark (custom, not a brand logo).
    let Some(manifest) = state.repo.get(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let key = crate::logos::key(manifest.logo.as_deref(), manifest.family.as_deref());
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        crate::logos::builtin(key),
    )
        .into_response()
}

fn logo_content_type(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    }
}

/// Serve a model file with single-range support.
async fn serve_model_file(
    State(state): State<AppState>,
    Path((id, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&state, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    let path = match state.repo.resolve_file(&id, &file) {
        Ok(path) => path,
        Err(err) => {
            let status = match &err {
                crate::control::models::repo::RepoError::ModelNotFound(_)
                | crate::control::models::repo::RepoError::FileMismatch { .. } => {
                    StatusCode::NOT_FOUND
                }
                _ => return internal_text(err),
            };
            return (status, err.to_string()).into_response();
        }
    };

    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(err) => return internal_text(err),
    };
    let len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(err) => return internal_text(err),
    };

    let Some(range_header) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return stream_full(file, len);
    };

    match parse_range(range_header, len) {
        Ok(range) => {
            if let Err(err) = file.seek(std::io::SeekFrom::Start(range.start)).await {
                return internal_text(err);
            }
            let body = Body::from_stream(ReaderStream::with_capacity(
                file.take(range.len()),
                FILE_STREAM_CHUNK,
            ));
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, range.len())
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", range.start, range.end, len),
                )
                .body(body)
                .expect("valid response")
        }
        Err(err) => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            err.to_string(),
        )
            .into_response(),
    }
}

/// Log the underlying I/O error server-side and return a generic 500 body.
fn internal_text(err: impl std::fmt::Display) -> Response {
    tracing::error!(%err, "public file/logo request failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
}

fn stream_full(file: tokio::fs::File, len: u64) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from_stream(ReaderStream::with_capacity(
            file,
            FILE_STREAM_CHUNK,
        )))
        .expect("valid response")
}

/// Inclusive byte range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub const fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RangeError {
    #[error("malformed Range header")]
    Malformed,
    #[error("multiple ranges are not supported")]
    MultipleRanges,
    #[error("range not satisfiable")]
    Unsatisfiable,
}

/// Parse a single-range `Range: bytes=...` header against a file length.
///
/// Supports `bytes=start-end`, `bytes=start-` and `bytes=-suffix`.
pub fn parse_range(value: &str, len: u64) -> Result<ByteRange, RangeError> {
    if len == 0 {
        return Err(RangeError::Unsatisfiable);
    }
    let rest = value
        .trim()
        .strip_prefix("bytes=")
        .ok_or(RangeError::Malformed)?;
    if rest.contains(',') {
        return Err(RangeError::MultipleRanges);
    }
    let (start_s, end_s) = rest.split_once('-').ok_or(RangeError::Malformed)?;

    if start_s.is_empty() {
        // Suffix range: last N bytes.
        let suffix: u64 = end_s.trim().parse().map_err(|_| RangeError::Malformed)?;
        if suffix == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        let start = len.saturating_sub(suffix);
        return Ok(ByteRange {
            start,
            end: len - 1,
        });
    }

    let start: u64 = start_s.trim().parse().map_err(|_| RangeError::Malformed)?;
    if start >= len {
        return Err(RangeError::Unsatisfiable);
    }
    let end = if end_s.trim().is_empty() {
        len - 1
    } else {
        end_s
            .trim()
            .parse::<u64>()
            .map_err(|_| RangeError::Malformed)?
            .min(len - 1)
    };
    if end < start {
        return Err(RangeError::Unsatisfiable);
    }
    Ok(ByteRange { start, end })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_closed_range() {
        assert_eq!(
            parse_range("bytes=0-99", 1000).unwrap(),
            ByteRange { start: 0, end: 99 }
        );
        assert_eq!(parse_range("bytes=10-19", 1000).unwrap().len(), 10);
    }

    #[test]
    fn parses_open_ended_range() {
        assert_eq!(
            parse_range("bytes=990-", 1000).unwrap(),
            ByteRange {
                start: 990,
                end: 999
            }
        );
    }

    #[test]
    fn parses_suffix_range() {
        assert_eq!(
            parse_range("bytes=-100", 1000).unwrap(),
            ByteRange {
                start: 900,
                end: 999
            }
        );
        assert_eq!(
            parse_range("bytes=-5000", 1000).unwrap(),
            ByteRange { start: 0, end: 999 }
        );
    }

    #[test]
    fn clamps_end_to_file_length() {
        assert_eq!(
            parse_range("bytes=0-999999", 1000).unwrap(),
            ByteRange { start: 0, end: 999 }
        );
    }

    #[test]
    fn rejects_bad_ranges() {
        assert_eq!(parse_range("items=0-1", 1000), Err(RangeError::Malformed));
        assert_eq!(
            parse_range("bytes=0-1,5-6", 1000),
            Err(RangeError::MultipleRanges)
        );
        assert_eq!(
            parse_range("bytes=1000-", 1000),
            Err(RangeError::Unsatisfiable)
        );
        assert_eq!(
            parse_range("bytes=5-4", 1000),
            Err(RangeError::Unsatisfiable)
        );
        assert_eq!(parse_range("bytes=-", 1000), Err(RangeError::Malformed));
        assert_eq!(parse_range("bytes=0-1", 0), Err(RangeError::Unsatisfiable));
    }
}
