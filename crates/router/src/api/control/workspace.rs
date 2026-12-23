//! `/control/workspace`: browse and read the sandboxed workspace that
/// router-side tools and the desktop console share.
///
/// Paths are confined to `<data_dir>/workspace` (or an authorized external
/// root) by [`crate::workspace`], so the console can preview files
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
    api::{RouterError, auth::authorize},
    state::AppState,
    workspace::{self, MAX_LISTED_FILES, WorkspaceFile, WorkspaceFileContent},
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

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    /// Absolute path (or `~/…` shorthand) typed after `@workspace`.
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BrowseDirEntry {
    /// Full absolute path of the child directory (usable as session `workspace`).
    pub path: String,
    /// Leaf directory name shown in the completion row.
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct BrowseResponse {
    /// Directory whose children were listed.
    pub parent: String,
    /// Child directories matching the last path segment.
    pub directories: Vec<BrowseDirEntry>,
    /// Canonical path when the typed `path` itself is an existing directory.
    pub exact: Option<String>,
}

/// `GET /control/workspace/browse?path=/abs/prefix`: list child directories for
/// `@workspace` path completion. Read-only and local to the router host.
pub async fn browse(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<BrowseResponse>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(browse_dirs(query.path.as_deref())))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::path::MAIN_SEPARATOR.to_string()))
}

fn expand_home(raw: &str) -> String {
    if raw == "~" {
        return home_dir().to_string_lossy().into_owned();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir().join(rest).to_string_lossy().into_owned();
    }
    raw.to_owned()
}

fn browse_dirs(raw_path: Option<&str>) -> BrowseResponse {
    let raw = raw_path.unwrap_or("").trim();
    let expanded = if raw.is_empty() {
        home_dir()
    } else {
        PathBuf::from(expand_home(raw))
    };
    let has_trailing_sep = raw.ends_with('/') || raw.ends_with('\\');
    let (parent_dir, prefix) = if has_trailing_sep {
        (expanded.clone(), String::new())
    } else {
        let prefix = expanded
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let parent = expanded
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(home_dir);
        (parent, prefix)
    };

    let exact = expanded
        .canonicalize()
        .ok()
        .filter(|p| p.is_dir() && p.parent().is_some())
        .map(|p| p.to_string_lossy().into_owned());

    let mut directories: Vec<BrowseDirEntry> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&parent_dir) {
        let needle = prefix.to_lowercase();
        let mut candidates: Vec<(bool, BrowseDirEntry)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') && !prefix.starts_with('.') {
                    return None;
                }
                let lower = name.to_lowercase();
                if !needle.is_empty() && !lower.contains(&needle) {
                    return None;
                }
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                Some((
                    lower.starts_with(&needle),
                    BrowseDirEntry {
                        path: path.to_string_lossy().into_owned(),
                        name,
                    },
                ))
            })
            .collect();
        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                a.1.name
                    .to_lowercase()
                    .cmp(&b.1.name.to_lowercase())
                    .then_with(|| a.1.name.cmp(&b.1.name))
            })
        });
        directories = candidates
            .into_iter()
            .take(30)
            .map(|(_, entry)| entry)
            .collect();
    }

    BrowseResponse {
        parent: parent_dir.to_string_lossy().into_owned(),
        directories,
        exact,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browse_dirs_completes_prefixes_and_tilde() {
        let root = std::env::temp_dir().join(format!(
            "bicycle-browse-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(root.join("alpha-sub")).unwrap();
        std::fs::create_dir_all(root.join("beta")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(root.join("alpha.txt"), b"not a dir").unwrap();

        // Trailing separator lists all visible children of that directory.
        let listed = browse_dirs(Some(&format!("{}/", root.display())));
        assert_eq!(listed.directories.len(), 2);
        assert!(listed.directories.iter().any(|d| d.name == "alpha-sub"));

        // Partial segment filters and ranks prefix matches first.
        let partial = browse_dirs(Some(&format!("{}/al", root.display())));
        assert_eq!(partial.directories.len(), 1);
        assert_eq!(partial.directories[0].name, "alpha-sub");
        assert_eq!(partial.exact, None);

        // Exact existing directory is reported via `exact` (canonicalized).
        let expected_exact = root
            .join("beta")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let exact = browse_dirs(Some(&root.join("beta").to_string_lossy()));
        assert_eq!(exact.exact.as_deref(), Some(expected_exact.as_str()));

        // Tilde expansion resolves to home directory.
        let home = expand_home("~");
        assert_eq!(home, home_dir().to_string_lossy().into_owned());

        let _ = std::fs::remove_dir_all(&root);
    }
}
