//! Sandboxed access to the router's workspace directory.
//!
//! The workspace (`<data_dir>/workspace`) is the only place router-side tools
//! and the desktop console may read from. Every path is resolved against the
//! canonical root and rejected when it escapes it, so a symlink or `../` can
//! never reach the rest of the disk.

use std::path::{Component, Path, PathBuf};

use serde::Serialize;

/// Bytes of one file returned to a model or the console.
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// Files returned by one listing.
pub const MAX_LISTED_FILES: usize = 2000;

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
pub fn validate_relative(path: &str) -> Result<(), String> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(format!("path {path:?} escapes the workspace"));
    }
    Ok(())
}

fn canonical_root(root: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root).map_err(|err| format!("cannot create workspace: {err}"))?;
    root.canonicalize()
        .map_err(|err| format!("cannot open workspace: {err}"))
}

/// Resolve `path` inside `root`, creating the root when needed.
///
/// Rejects absolute paths, `..`, and anything that canonicalizes outside the
/// root (symlinks included), as well as non-files.
pub fn resolve_file(root: &Path, path: &str) -> Result<PathBuf, String> {
    validate_relative(path)?;
    let root = canonical_root(root)?;
    let target = root
        .join(path)
        .canonicalize()
        .map_err(|err| format!("cannot open {path:?}: {err}"))?;
    if !target.starts_with(&root) {
        return Err(format!("path {path:?} escapes the workspace"));
    }
    if !target.is_file() {
        return Err(format!("{path:?} is not a file"));
    }
    Ok(target)
}

/// Resolve a subdirectory of `root`, creating it (and parents) when missing.
///
/// The returned path is canonical and always inside `root`, so callers can use
/// it as the sandbox root for a session-scoped workspace.
pub fn resolve_dir(root: &Path, relative: &str) -> Result<PathBuf, String> {
    validate_relative(relative)?;
    let root = canonical_root(root)?;
    let target = root.join(relative);
    std::fs::create_dir_all(&target).map_err(|err| format!("cannot create {relative:?}: {err}"))?;
    let target = target
        .canonicalize()
        .map_err(|err| format!("cannot open {relative:?}: {err}"))?;
    if !target.starts_with(&root) {
        return Err(format!("path {relative:?} escapes the workspace"));
    }
    if !target.is_dir() {
        return Err(format!("{relative:?} is not a directory"));
    }
    Ok(target)
}

/// Recursively list directories under `root`; the root itself is `""`.
pub fn list_dirs(root: &Path, limit: usize) -> Result<Vec<String>, String> {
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
pub fn read_text(root: &Path, path: &str) -> Result<WorkspaceFileContent, String> {
    let target = resolve_file(root, path)?;
    let bytes = std::fs::read(&target).map_err(|err| format!("cannot read {path:?}: {err}"))?;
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
pub fn list(root: &Path, limit: usize) -> Result<Vec<WorkspaceFile>, String> {
    std::fs::create_dir_all(root).map_err(|err| format!("cannot create workspace: {err}"))?;
    let root = root
        .canonicalize()
        .map_err(|err| format!("cannot open workspace: {err}"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
