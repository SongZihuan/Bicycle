//! Sandboxed access to the router's workspace directory.
//!
//! The workspace (`<data_dir>/workspace`) is the only place router-side tools
//! and the desktop console may read from. Every path is resolved against the
//! canonical root and rejected when it escapes it, so a symlink or `../` can
//! never reach the rest of the disk.

use std::{
    io,
    path::{Component, Path, PathBuf},
};

use serde::Serialize;

/// Bytes of one file returned to a model or the console.
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// Files returned by one listing.
pub const MAX_LISTED_FILES: usize = 2000;

/// Failures while resolving or reading inside a sandboxed workspace.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("path {path:?} escapes the workspace")]
    PathEscape { path: String },
    #[error("workspace {path:?} is outside the allowed roots (add it to [agent] workspace_roots)")]
    OutsideAllowedRoots { path: String },
    #[error("{path:?} is not a file")]
    NotAFile { path: String },
    #[error("{path:?} is not a directory")]
    NotADirectory { path: String },
    #[error("cannot create workspace: {source}")]
    CreateRoot {
        #[source]
        source: io::Error,
    },
    #[error("cannot open workspace: {source}")]
    OpenRoot {
        #[source]
        source: io::Error,
    },
    #[error("cannot create {relative:?}: {source}")]
    CreateDir {
        relative: String,
        #[source]
        source: io::Error,
    },
    #[error("cannot open {path:?}: {source}")]
    OpenPath {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("cannot read {path:?}: {source}")]
    ReadFile {
        path: String,
        #[source]
        source: io::Error,
    },
}

/// One file in a workspace listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceFile {
    /// Path relative to the workspace root, `/`-separated.
    pub path: String,
    pub size: u64,
}

/// One file's text content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceFileContent {
    pub path: String,
    pub content: String,
    /// The file was longer than [`MAX_FILE_BYTES`] and was cut.
    pub truncated: bool,
}

/// Validate a workspace-relative path: no absolute prefix, drive or `..`.
pub fn validate_relative(path: &str) -> Result<(), WorkspaceError> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(WorkspaceError::PathEscape {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn canonical_root(root: &Path) -> Result<PathBuf, WorkspaceError> {
    std::fs::create_dir_all(root).map_err(|source| WorkspaceError::CreateRoot { source })?;
    root.canonicalize()
        .map_err(|source| WorkspaceError::OpenRoot { source })
}

/// Resolve `path` inside `root`, creating the root when needed.
///
/// Rejects absolute paths, `..`, and anything that canonicalizes outside the
/// root (symlinks included), as well as non-files.
pub fn resolve_file(root: &Path, path: &str) -> Result<PathBuf, WorkspaceError> {
    validate_relative(path)?;
    let root = canonical_root(root)?;
    let target = root
        .join(path)
        .canonicalize()
        .map_err(|source| WorkspaceError::OpenPath {
            path: path.to_owned(),
            source,
        })?;
    if !target.starts_with(&root) {
        return Err(WorkspaceError::PathEscape {
            path: path.to_owned(),
        });
    }
    if !target.is_file() {
        return Err(WorkspaceError::NotAFile {
            path: path.to_owned(),
        });
    }
    Ok(target)
}

/// Resolve a subdirectory of `root`, creating it (and parents) when missing.
///
/// The returned path is canonical and always inside `root`, so callers can use
/// it as the sandbox root for a session-scoped workspace.
pub fn resolve_dir(root: &Path, relative: &str) -> Result<PathBuf, WorkspaceError> {
    validate_relative(relative)?;
    let root = canonical_root(root)?;
    let target = root.join(relative);
    std::fs::create_dir_all(&target).map_err(|source| WorkspaceError::CreateDir {
        relative: relative.to_owned(),
        source,
    })?;
    let target = target
        .canonicalize()
        .map_err(|source| WorkspaceError::OpenPath {
            path: relative.to_owned(),
            source,
        })?;
    if !target.starts_with(&root) {
        return Err(WorkspaceError::PathEscape {
            path: relative.to_owned(),
        });
    }
    if !target.is_dir() {
        return Err(WorkspaceError::NotADirectory {
            path: relative.to_owned(),
        });
    }
    Ok(target)
}

/// Resolve a workspace selector to a directory.
///
/// - `""` → the default workspace root;
/// - a relative path → a subdirectory of the default root (created);
/// - an absolute path → an existing directory inside one of `extra_roots`
///   (or the default root), so a session can work in a real project folder
///   without opening the whole disk.
pub fn resolve_workspace(
    default_root: &Path,
    extra_roots: &[PathBuf],
    selector: &str,
) -> Result<PathBuf, WorkspaceError> {
    let selector = selector.trim();
    if !Path::new(selector).is_absolute() {
        return resolve_dir(default_root, selector);
    }
    let target = Path::new(selector)
        .canonicalize()
        .map_err(|source| WorkspaceError::OpenPath {
            path: selector.to_owned(),
            source,
        })?;
    if !target.is_dir() {
        return Err(WorkspaceError::NotADirectory {
            path: selector.to_owned(),
        });
    }
    let default_root = canonical_root(default_root)?;
    let allowed = std::iter::once(default_root.as_path())
        .chain(extra_roots.iter().map(PathBuf::as_path))
        .filter_map(|root| root.canonicalize().ok());
    for root in allowed {
        if target.starts_with(&root) {
            return Ok(target);
        }
    }
    Err(WorkspaceError::OutsideAllowedRoots {
        path: selector.to_owned(),
    })
}

/// Recursively list directories under `root`; the root itself is `""`.
pub fn list_dirs(root: &Path, limit: usize) -> Result<Vec<String>, WorkspaceError> {
    let root = canonical_root(root)?;
    let limit = limit.clamp(1, 500);
    let mut dirs = vec![String::new()];
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if dirs.len() >= limit {
                break;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let path = entry.path();
            if let Ok(relative) = path.strip_prefix(&root) {
                dirs.push(relative.to_string_lossy().replace('\\', "/"));
            }
            stack.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// Read one workspace file as (lossy) UTF-8, truncated to [`MAX_FILE_BYTES`].
pub fn read_text(root: &Path, path: &str) -> Result<WorkspaceFileContent, WorkspaceError> {
    let target = resolve_file(root, path)?;
    let bytes = std::fs::read(&target).map_err(|source| WorkspaceError::ReadFile {
        path: path.to_owned(),
        source,
    })?;
    let truncated = bytes.len() > MAX_FILE_BYTES;
    let cut = if truncated {
        let mut cut = MAX_FILE_BYTES;
        while cut > 0 && std::str::from_utf8(&bytes[..cut]).is_err() {
            cut -= 1;
        }
        cut
    } else {
        bytes.len()
    };
    let mut content = String::from_utf8_lossy(&bytes[..cut]).into_owned();
    if truncated {
        content.push_str("\n…（已截断）");
    }
    Ok(WorkspaceFileContent {
        path: path.to_owned(),
        content,
        truncated,
    })
}

/// Recursively list regular files, sorted by path.
///
/// Hidden entries and symlinks are skipped; `limit` caps the result.
pub fn list(root: &Path, limit: usize) -> Result<Vec<WorkspaceFile>, WorkspaceError> {
    let root = canonical_root(root)?;
    let limit = limit.clamp(1, MAX_LISTED_FILES);
    let mut files = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // An unreadable subdirectory is skipped, not fatal.
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if files.len() >= limit {
                break;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            let path = entry.path();
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(&root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                files.push(WorkspaceFile {
                    path: relative,
                    size,
                });
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

