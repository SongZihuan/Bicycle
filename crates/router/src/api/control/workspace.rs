//! `/control/workspace`: browse and read the sandboxed workspace that
//! router-side tools and the desktop console share.
//!
//! Paths are confined to `<data_dir>/workspace` by [`crate::agent::workspace`], so the
//! console can preview files without gaining access to the rest of the disk.

use std::path::PathBuf;

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use crate::{
    agent::workspace::{self, MAX_LISTED_FILES, WorkspaceFile, WorkspaceFileContent},
    api::auth::authorize,
    state::AppState,
};
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// Subdirectory of the workspace root ("" = the root itself).
    #[serde(default)]
    pub root: Option<String>,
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
    #[serde(default)]
    pub root: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateDirRequest {
    /// New directory, relative to the workspace root.
    pub path: String,
}

/// One selectable workspace entry for the desktop picker.
#[derive(Debug, Serialize)]
pub struct WorkspaceDir {
    /// Value stored in the session (`""`, `docs`, or an absolute path).
    pub value: String,
    pub label: String,
    /// Group label, e.g. `本机工作区` or `外部目录`.
    pub group: String,
}

#[derive(Debug, Serialize)]
pub struct DirsResponse {
    pub directories: Vec<WorkspaceDir>,
}

/// `GET /control/workspace`: files under the workspace root.
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<WorkspaceListing>, Response> {
    authorize(&state, &headers)?;
    let root = workspace_root(&state, query.root.as_deref())?;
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
    let root = workspace_root(&state, query.root.as_deref())?;
    workspace::read_text(&root, &query.path)
        .map(Json)
        .map_err(bad_request)
}

/// `GET /control/workspace/dirs`: selectable workspace directories.
///
/// The default workspace (and its subdirectories) first, then every
/// `[agent] workspace_roots` entry that exists.
pub async fn dirs(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DirsResponse>, Response> {
    authorize(&state, &headers)?;
    let root = state.config.data_dir.join("workspace");
    let mut directories = Vec::new();
    for sub in workspace::list_dirs(&root, 400).map_err(bad_request)? {
        directories.push(WorkspaceDir {
            label: if sub.is_empty() {
                "/（根目录）".to_owned()
            } else {
                format!("/{sub}")
            },
            value: sub,
            group: "本机工作区".to_owned(),
        });
    }
    for extra in &state.config.agent.workspace_roots {
        let Ok(path) = extra.canonicalize() else {
            continue;
        };
        if !path.is_dir() {
            continue;
        }
        let value = path.to_string_lossy().into_owned();
        directories.push(WorkspaceDir {
            label: value.clone(),
            value,
            group: "外部目录".to_owned(),
        });
    }
    Ok(Json(DirsResponse { directories }))
}

/// `POST /control/workspace/dirs` with `{ "path": "project-a" }`.
pub async fn create_dir(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateDirRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), Response> {
    authorize(&state, &headers)?;
    if request.path.trim().is_empty() {
        return Err(bad_request("`path` must not be empty".into()));
    }
    let root = workspace::resolve_dir(&state.config.data_dir.join("workspace"), "")
        .map_err(bad_request)?;
    let created = workspace::resolve_dir(&root, request.path.trim()).map_err(bad_request)?;
    let relative = created
        .strip_prefix(&root)
        .unwrap_or(&created)
        .to_string_lossy()
        .replace('\\', "/");
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "created": relative })),
    ))
}

/// The selected workspace: the sandbox root, one of its subdirectories, or an
/// authorized external directory.
fn workspace_root(state: &AppState, root: Option<&str>) -> Result<PathBuf, Response> {
    workspace::resolve_workspace(
        &state.config.data_dir.join("workspace"),
        &state.config.agent.workspace_roots,
        root.unwrap_or(""),
    )
    .map_err(bad_request)
}

fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}
