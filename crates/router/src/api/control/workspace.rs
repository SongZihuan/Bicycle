//! `/control/workspace`: browse and read the sandboxed workspace that
/// router-side tools and the desktop console share.
///
/// Paths are confined to `<data_dir>/workspace` (or an authorized external
/// root) by [`crate::agent::workspace`], so the console can preview files
/// without gaining access to the rest of the disk.
use std::path::PathBuf;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use axum_extra::extract::Query;
use serde::{Deserialize, Serialize};

use crate::{
    agent::workspace::{self, MAX_LISTED_FILES, WorkspaceFile, WorkspaceFileContent},
    api::{RouterError, auth::authorize},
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

#[derive(Debug, Deserialize)]
pub struct AddRootRequest {
    /// Absolute path of an existing directory to authorize as a workspace root.
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct AddRootResponse {
    /// Canonical path stored in session `workspace` values.
    pub root: String,
    /// Updated picker listing, including the newly added root.
    pub directories: Vec<WorkspaceDir>,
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
) -> Result<Json<WorkspaceListing>, RouterError> {
    authorize(&state, &headers)?;
    let root = workspace_root(&state, query.root.as_deref()).await?;
    let limit = query
        .limit
        .unwrap_or(MAX_LISTED_FILES)
        .clamp(1, MAX_LISTED_FILES);
    let mut files = workspace::list(&root, limit)?;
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
) -> Result<Json<WorkspaceFileContent>, RouterError> {
    authorize(&state, &headers)?;
    let root = workspace_root(&state, query.root.as_deref()).await?;
    Ok(Json(workspace::read_text(&root, &query.path)?))
}

/// `GET /control/workspace/dirs`: selectable workspace directories.
///
/// The default workspace (and its subdirectories) first, then every allowed
/// external root (`[agent] workspace_roots` and roots added via `add_root`).
pub async fn dirs(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DirsResponse>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(DirsResponse {
        directories: build_dirs(&state).await?,
    }))
}

/// `POST /control/workspace/roots` with `{ "path": "/abs/dir" }`.
///
/// Authorizes an external directory for sessions and future tool calls, and
/// persists it in `sessions.db` so it stays selectable across restarts.
pub async fn add_root(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<AddRootRequest>,
) -> Result<Json<AddRootResponse>, RouterError> {
    authorize(&state, &headers)?;
    let canonical = workspace::authorize_external_root(&request.path)?;
    state.sessions.add_workspace_root(&canonical).await?;
    let root = canonical.to_string_lossy().into_owned();
    Ok(Json(AddRootResponse {
        root,
        directories: build_dirs(&state).await?,
    }))
}

async fn build_dirs(state: &AppState) -> Result<Vec<WorkspaceDir>, RouterError> {
    let root = workspace::resolve_dir(&state.config.data_dir.join("workspace"), "")?;
    let default_canonical = root.canonicalize().ok();
    let mut directories = Vec::new();
    for sub in workspace::list_dirs(&root, 400)? {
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
    for path in state.workspace_roots().await {
        if default_canonical.as_ref() == Some(&path) {
            continue;
        }
        let value = path.to_string_lossy().into_owned();
        directories.push(WorkspaceDir {
            label: value.clone(),
            value,
            group: "外部目录".to_owned(),
        });
    }
    Ok(directories)
}

/// `POST /control/workspace/dirs` with `{ "path": "project-a" }`.
pub async fn create_dir(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateDirRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), RouterError> {
    authorize(&state, &headers)?;
    if request.path.trim().is_empty() {
        return Err(RouterError::bad_request("`path` must not be empty"));
    }
    let root = workspace::resolve_dir(&state.config.data_dir.join("workspace"), "")?;
    let created = workspace::resolve_dir(&root, request.path.trim())?;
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
async fn workspace_root(state: &AppState, root: Option<&str>) -> Result<PathBuf, RouterError> {
    Ok(workspace::resolve_workspace(
        &state.config.data_dir.join("workspace"),
        &state.workspace_roots().await,
        root.unwrap_or(""),
    )?)
}
