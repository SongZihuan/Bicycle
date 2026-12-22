//! `/control/workspace`: browse and read the sandboxed workspace that
//! router-side tools and the desktop console share.
//!
//! Paths are confined to `<data_dir>/workspace` by [`crate::workspace`], so the
//! console can preview files without gaining access to the rest of the disk.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use crate::{
    control_api::authorize,
    http::AppState,
    workspace::{self, MAX_LISTED_FILES, WorkspaceFile, WorkspaceFileContent},
};

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// Case-insensitive substring filter on the relative path.
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct WorkspaceListing {
    pub files: Vec<WorkspaceFile>,
    /// The walk stopped at the limit; narrow the query to see the rest.
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct FileQuery {
    pub path: String,
}

/// `GET /control/workspace`: files under the workspace root.
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<WorkspaceListing>, Response> {
    authorize(&state, &headers)?;
    let root = state.config.data_dir.join("workspace");
    let limit = query
        .limit
        .unwrap_or(MAX_LISTED_FILES)
        .clamp(1, MAX_LISTED_FILES);
    let mut files = workspace::list(&root, limit).map_err(bad_request)?;
    let truncated = files.len() >= limit;
    if let Some(needle) = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|query| !query.is_empty())
    {
        let needle = needle.to_lowercase();
        files.retain(|file| file.path.to_lowercase().contains(&needle));
    }
    Ok(Json(WorkspaceListing { files, truncated }))
}

/// `GET /control/workspace/file?path=...`: one text file (truncated at 256 KiB).
pub async fn file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FileQuery>,
) -> Result<Json<WorkspaceFileContent>, Response> {
    authorize(&state, &headers)?;
    let root = state.config.data_dir.join("workspace");
    workspace::read_text(&root, &query.path)
        .map(Json)
        .map_err(bad_request)
}

fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}
