//! `GET /control/logs`: read and filter rolling log files.

use std::path::PathBuf;

use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
    response::Response,
};
use serde::{Deserialize, Serialize};

use crate::{
    api::{auth::authorize, errors::internal},
    state::AppState,
};

/// Default and maximum number of log lines returned by `/control/logs`.
const LOG_LINES_DEFAULT: usize = 300;
const LOG_LINES_MAX: usize = 2000;
/// Bytes read from the end of the file: enough for the requested lines.
const LOG_TAIL_BYTES: u64 = 512 * 1024;

/// One parsed log line.
/// One parsed log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogLine {
    /// Timestamp as written by tracing, e.g. `2026-12-20T04:50:32.379042Z`.
    pub ts: String,
    /// `TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR` or `OTHER`.
    pub level: String,
    /// Everything after the level.
    pub message: String,
}

/// `GET /control/logs` response: the tail of the newest rolling log file.
#[derive(Debug, Clone, Serialize)]
pub struct LogPage {
    pub file: Option<String>,
    pub lines: Vec<LogLine>,
    /// The file held more matching lines than were returned.
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    /// Minimum level: `info` keeps info/warn/error, `warn` keeps warn/error.
    #[serde(default)]
    pub level: Option<String>,
}

/// `GET /control/logs?limit=300&level=warn`: tail of the newest rolling log file.
pub async fn logs(
    State(state): State<AppState>,
    Query(query): Query<LogQuery>,
    headers: HeaderMap,
) -> Result<Json<LogPage>, Response> {
    authorize(&state, &headers)?;
    let config = &state.config.log;
    let empty = LogPage {
        file: None,
        lines: Vec::new(),
        truncated: false,
    };
    if !config.file {
        return Ok(Json(empty));
    }
    let Some(path) = newest_log_file(&config.dir, &config.file_prefix) else {
        return Ok(Json(empty));
    };
    let limit = query
        .limit
        .unwrap_or(LOG_LINES_DEFAULT)
        .clamp(1, LOG_LINES_MAX);
    let (lines, truncated) = read_log_tail(&path, limit, query.level.as_deref())
        .map_err(|err| internal(format!("read {}: {err}", path.display())))?;
    Ok(Json(LogPage {
        file: Some(path.display().to_string()),
        lines,
        truncated,
    }))
}

/// Newest `<prefix>` / `<prefix>.*` file in `dir` (daily files sort by date).
fn newest_log_file(dir: &std::path::Path, prefix: &str) -> Option<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_log_file(path, prefix))
        .collect();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files.into_iter().next()
}

fn is_log_file(path: &std::path::Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == prefix || name.starts_with(&format!("{prefix}.")))
}

/// Reads the last [`LOG_TAIL_BYTES`] of `path` and returns the newest matching
/// lines (at most `limit`), plus whether older matching lines were dropped.
fn read_log_tail(
    path: &std::path::Path,
    limit: usize,
    level: Option<&str>,
) -> std::io::Result<(Vec<LogLine>, bool)> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut bytes)?;

    let text = String::from_utf8_lossy(&bytes);
    // A tail can start mid-line: drop the first partial line.
    let mut lines: Vec<LogLine> = text
        .lines()
        .skip(if start > 0 { 1 } else { 0 })
        .filter_map(parse_log_line)
        .collect();
    if let Some(level) = level {
        let minimum = severity(level.trim()).unwrap_or(0);
        lines.retain(|line| severity(&line.level).unwrap_or(0) >= minimum);
    }
    let truncated = lines.len() > limit;
    if truncated {
        lines.drain(..lines.len() - limit);
    }
    Ok((lines, truncated))
}

/// One tracing line: `2026-12-20T…Z  INFO message`. Lines without a level
/// (e.g. continuation lines) are kept as `OTHER`.
fn parse_log_line(raw: &str) -> Option<LogLine> {
    let raw = raw.trim_end_matches('\r');
    if raw.is_empty() {
        return None;
    }
    let (ts, rest) = raw.split_once(' ')?;
    let rest = rest.trim_start();
    let (level, message) = match rest.split_once(' ') {
        Some((level, message)) if severity(level).is_some() => {
            (level.to_owned(), message.to_owned())
        }
        _ => ("OTHER".to_owned(), rest.to_owned()),
    };
    Some(LogLine {
        ts: ts.to_owned(),
        level,
        message,
    })
}

/// Numeric severity used for minimum-level filtering.
fn severity(level: &str) -> Option<u8> {
    match level.to_ascii_uppercase().as_str() {
        "TRACE" => Some(1),
        "DEBUG" => Some(2),
        "INFO" | "OTHER" => Some(3),
        "WARN" => Some(4),
        "ERROR" => Some(5),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bicycle-desktop-logs-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn newest_log_file_picks_the_latest_rolling_file() {
        let dir = log_dir("newest");
        for name in [
            "router.2026-12-18",
            "router.2026-12-20",
            "router.2026-12-19",
            "notes.txt",
        ] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let newest = newest_log_file(&dir, "router").unwrap();
        assert_eq!(newest.file_name().unwrap(), "router.2026-12-20");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn log_tail_parses_filters_and_limits() {
        let dir = log_dir("tail");
        let file = dir.join("router.2026-12-20");
        std::fs::write(
            &file,
            "2026-12-20T04:50:32.000000Z  INFO router started\n\
             2026-12-20T04:50:33.000000Z DEBUG hidden detail\n\
             2026-12-20T04:50:34.000000Z  WARN disk almost full\n\
             2026-12-20T04:50:35.000000Z ERROR worker failed\n",
        )
        .unwrap();

        let (lines, truncated) = read_log_tail(&file, 10, None).unwrap();
        assert_eq!(lines.len(), 4);
        assert!(!truncated);
        assert_eq!(lines[0].level, "INFO");
        assert_eq!(lines[0].message, "router started");

        // Minimum level: warn keeps warn and error.
        let (warn, _) = read_log_tail(&file, 10, Some("warn")).unwrap();
        assert_eq!(
            warn.iter()
                .map(|line| line.level.as_str())
                .collect::<Vec<_>>(),
            ["WARN", "ERROR"]
        );

        // Limits keep the newest lines and report the truncation.
        let (newest, truncated) = read_log_tail(&file, 2, None).unwrap();
        assert!(truncated);
        assert_eq!(newest.len(), 2);
        assert_eq!(newest[1].level, "ERROR");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
