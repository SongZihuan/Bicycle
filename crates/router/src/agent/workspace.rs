//! Sandboxed access to the router's workspace directory.
//!
//! The workspace (`<data_dir>/workspace`) is the only place router-side tools
//! and the desktop console may read from. Every path is resolved against the
//! canonical root and rejected when it escapes it, so a symlink or `../` can
//! never reach the rest of the disk.

use std::{
    io::{self, Read},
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
    #[error(
        "workspace {path:?} is outside the allowed roots (select it with + in the console or add it to [agent] workspace_roots)"
    )]
    OutsideAllowedRoots { path: String },
    #[error(
        "workspace root {path:?} must be an existing absolute directory other than the filesystem root"
    )]
    InvalidExternalRoot { path: String },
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

/// Validate and canonicalize an external directory to authorize as a
/// workspace root. Relative paths, missing directories and the bare
/// filesystem root are rejected.
pub fn authorize_external_root(path: &str) -> Result<PathBuf, WorkspaceError> {
    let trimmed = path.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_absolute() {
        return Err(WorkspaceError::InvalidExternalRoot {
            path: trimmed.to_owned(),
        });
    }
    let target = Path::new(trimmed)
        .canonicalize()
        .map_err(|source| WorkspaceError::OpenPath {
            path: trimmed.to_owned(),
            source,
        })?;
    if !target.is_dir() || target.parent().is_none() {
        return Err(WorkspaceError::InvalidExternalRoot {
            path: trimmed.to_owned(),
        });
    }
    Ok(target)
}

/// Recursively list directories under `root`; the root itself is `""`.
pub fn list_dirs(root: &Path, limit: usize) -> Result<Vec<String>, WorkspaceError> {
    let root = canonical_root(root)?;
    let limit = limit.clamp(1, 500);
    let mut dirs = vec![String::new()];
    let mut stack = vec![root.clone()];
    'walk: while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        // Sort per directory so hitting `limit` truncates deterministically.
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if dirs.len() >= limit {
                break 'walk;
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
    // Read at most MAX_FILE_BYTES + 1 bytes so multi-GB files cannot exhaust memory.
    let file = std::fs::File::open(&target).map_err(|source| WorkspaceError::OpenPath {
        path: path.to_owned(),
        source,
    })?;
    let mut bytes = Vec::with_capacity(MAX_FILE_BYTES.min(64 * 1024));
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| WorkspaceError::ReadFile {
            path: path.to_owned(),
            source,
        })?;
    let truncated = bytes.len() > MAX_FILE_BYTES;
    let prefix = &bytes[..bytes.len().min(MAX_FILE_BYTES)];
    let cut = match std::str::from_utf8(prefix) {
        Ok(_) => prefix.len(),
        // Cut at the exact end of the last complete UTF-8 code point.
        Err(err) => err.valid_up_to(),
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
    'walk: while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // An unreadable subdirectory is skipped, not fatal.
            Err(_) => continue,
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if files.len() >= limit {
                break 'walk;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io, path::PathBuf};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-workspace-{name}-{}-{}",
            std::process::id(),
            bicycle_protocol::session::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_inside_and_rejects_escapes() {
        let root = temp_dir("read");
        std::fs::write(root.join("notes.txt"), "年假 10 天").unwrap();
        let outside = root
            .parent()
            .unwrap()
            .join(format!("outside-{}.txt", std::process::id()));
        std::fs::write(&outside, "secret").unwrap();

        assert_eq!(read_text(&root, "notes.txt").unwrap().content, "年假 10 天");
        assert!(resolve_file(&root, "../outside.txt").is_err());
        assert!(resolve_file(&root, "/etc/hosts").is_err());
        assert!(resolve_file(&root, "missing.txt").is_err());

        std::fs::remove_dir_all(root).ok();
        std::fs::remove_file(outside).ok();
    }

    #[test]
    fn read_text_truncates_large_files_on_utf8_boundaries() {
        let root = temp_dir("truncate");
        let mut text = "a".repeat(MAX_FILE_BYTES - 2);
        text.push('好');
        text.push_str(&"b".repeat(100));
        std::fs::write(root.join("big.txt"), &text).unwrap();

        let got = read_text(&root, "big.txt").unwrap();
        assert!(got.truncated);
        assert!(got.content.ends_with("\n…（已截断）"));
        // The 3-byte character straddling the cut is dropped rather than mangled.
        let body = got.content.strip_suffix("\n…（已截断）").unwrap();
        assert_eq!(body, "a".repeat(MAX_FILE_BYTES - 2));

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn lists_files_recursively_without_hidden_entries() {
        let root = temp_dir("list");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("docs").join("b.md"), "bb").unwrap();
        std::fs::write(root.join(".hidden"), "h").unwrap();

        let files = list(&root, 10).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| (file.path.as_str(), file.size))
                .collect::<Vec<_>>(),
            vec![("a.txt", 1), ("docs/b.md", 2)]
        );
        assert_eq!(list(&root, 1).unwrap().len(), 1);
        assert_eq!(
            list(&root, 1).unwrap()[0].path,
            "a.txt",
            "cutoff is deterministic"
        );

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn resolves_and_lists_subdirectories() {
        let root = temp_dir("dirs");
        std::fs::create_dir_all(root.join("docs").join("legal")).unwrap();
        std::fs::write(root.join("docs").join("a.md"), "a").unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();

        let docs = resolve_dir(&root, "docs").unwrap();
        assert!(docs.ends_with("docs"));
        assert!(docs.is_dir());
        // Missing directories are created on demand.
        let fresh = resolve_dir(&root, "project/src").unwrap();
        assert!(fresh.is_dir());

        let dirs = list_dirs(&root, 100).unwrap();
        assert_eq!(
            dirs,
            vec!["", "docs", "docs/legal", "project", "project/src"]
        );
        assert!(resolve_dir(&root, "../outside").is_err());
        assert!(list_dirs(&root, 1).unwrap().len() <= 1);

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn workspace_selectors_stay_within_allowed_roots() {
        let root = temp_dir("select");
        let project = temp_dir("project");
        let outside = temp_dir("outside");
        let extra = vec![project.clone()];

        assert_eq!(
            resolve_workspace(&root, &extra, "").unwrap(),
            root.canonicalize().unwrap()
        );
        assert!(
            resolve_workspace(&root, &extra, "docs")
                .unwrap()
                .ends_with("docs")
        );
        assert_eq!(
            resolve_workspace(&root, &extra, project.to_str().unwrap()).unwrap(),
            project.canonicalize().unwrap()
        );
        // A directory outside every allowed root is rejected.
        assert!(resolve_workspace(&root, &extra, outside.to_str().unwrap()).is_err());
        // The default root is implicitly allowed as an absolute path.
        assert_eq!(
            resolve_workspace(&root, &extra, root.to_str().unwrap()).unwrap(),
            root.canonicalize().unwrap()
        );

        for dir in [root, project, outside] {
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn external_roots_must_be_existing_absolute_directories() {
        let project = temp_dir("auth-root");
        std::fs::write(project.join("a.txt"), "a").unwrap();

        assert_eq!(
            authorize_external_root(project.to_str().unwrap()).unwrap(),
            project.canonicalize().unwrap()
        );
        assert!(authorize_external_root("").is_err());
        assert!(authorize_external_root("relative/path").is_err());
        assert!(authorize_external_root("/definitely/missing/bicycle").is_err());
        assert!(authorize_external_root("/").is_err());
        assert!(authorize_external_root(project.join("a.txt").to_str().unwrap()).is_err());

        std::fs::remove_dir_all(project).ok();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_pointing_outside_the_workspace_are_rejected() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("symlink");
        let outside = temp_dir("symlink-outside");
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        symlink(outside.join("secret.txt"), root.join("leak.txt")).unwrap();
        symlink(&outside, root.join("leak-dir")).unwrap();

        assert!(matches!(
            resolve_file(&root, "leak.txt"),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(matches!(
            resolve_dir(&root, "leak-dir"),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(list(&root, 100).unwrap().is_empty());

        std::fs::remove_dir_all(root).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    #[test]
    fn workspace_errors_keep_io_error_sources() {
        let dir = temp_dir("sources");
        let missing = read_text(&dir, "missing.txt").unwrap_err();
        let source = std::error::Error::source(&missing).expect("io error is a source");
        assert_eq!(
            source.downcast_ref::<io::Error>().map(|err| err.kind()),
            Some(io::ErrorKind::NotFound)
        );

        // A file where the workspace directory should be fails `create_dir_all`.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        let root_err = resolve_file(&blocker, "notes.txt").unwrap_err();
        assert!(matches!(root_err, WorkspaceError::CreateRoot { .. }));
        assert!(std::error::Error::source(&root_err).is_some());

        std::fs::remove_dir_all(dir).ok();
    }
}
