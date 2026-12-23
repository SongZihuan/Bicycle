//! Sandboxed file access for the agent.
//!
//! Files are never returned whole to a small model. [`Workspace::read_window`]
//! returns a bounded line window with a continuation cursor,
//! [`Workspace::outline`] gives a cheap map of a file, and
//! [`Workspace::search`] finds the lines worth reading.

use std::{
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use serde::Serialize;

/// Bytes of one file returned by the console-facing whole-file reader.
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// Files returned by one recursive listing.
pub const MAX_LISTED_FILES: usize = 2000;

/// Lines returned by one window when the caller does not choose.
pub const DEFAULT_WINDOW_LINES: usize = 120;
/// Characters returned by one window when the caller does not choose.
pub const DEFAULT_WINDOW_CHARS: usize = 12_000;
/// Hard cap on lines per window.
pub const MAX_WINDOW_LINES: usize = 400;
/// Hard cap on characters per window.
pub const MAX_WINDOW_CHARS: usize = 48_000;
/// Entries returned by one directory listing.
pub const MAX_DIR_ENTRIES: usize = 500;
/// Outline entries returned by one outline call.
pub const MAX_OUTLINE_ENTRIES: usize = 200;
/// Search hits returned by one search call.
pub const MAX_SEARCH_HITS: usize = 50;

/// Workspace resolution or file access failure.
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
    #[error("cannot create workspace root: {source}")]
    CreateRoot {
        #[source]
        source: io::Error,
    },
    #[error("cannot open workspace root: {source}")]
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
    #[error("cannot list {path:?}: {source}")]
    ListDir {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("query must not be empty")]
    EmptyQuery,
}

/// One bounded window of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileWindow {
    pub path: String,
    /// First line in the window (1-based).
    pub start_line: usize,
    /// Last line in the window (1-based; `start_line - 1` when empty).
    pub end_line: usize,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub text: String,
    /// More lines exist after this window.
    pub truncated: bool,
    /// Pass as `start_line` to continue, when `truncated`.
    pub next_start_line: Option<usize>,
    /// The last line was itself cut at the character budget.
    pub line_truncated: bool,
}

/// One file in a recursive workspace listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceFile {
    /// Path relative to the workspace root, `/`-separated.
    pub path: String,
    pub size: u64,
}

/// One whole file read by the console-facing reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceFileContent {
    pub path: String,
    pub content: String,
    /// The file was longer than [`MAX_FILE_BYTES`] and was cut.
    pub truncated: bool,
}

/// One interesting line in a file outline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutlineEntry {
    pub line: usize,
    pub kind: String,
    pub text: String,
}

/// Cheap structural map of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileOutline {
    pub path: String,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub entries: Vec<OutlineEntry>,
    pub truncated: bool,
}

/// One matching line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub line: usize,
    pub text: String,
}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirEntry {
    /// `/`-separated path relative to the workspace root.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// A directory that all agent file reads are confined to.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// Open (creating when missing) and canonicalize a workspace root.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, WorkspaceError> {
        Ok(Self {
            root: canonical_root(&root.into())?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Read a whole text file for local processing (chunking, map-reduce).
    ///
    /// This is *not* a prompt-sized read: callers must split or summarize the
    /// result before sending it to a model. At most `max_bytes` are returned;
    /// the boolean says whether the file was cut.
    pub fn read_text(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> Result<(String, bool), WorkspaceError> {
        let file = self.resolve_file(path)?;
        let bytes = std::fs::read(&file).map_err(|source| WorkspaceError::ReadFile {
            path: path.to_owned(),
            source,
        })?;
        let truncated = bytes.len() > max_bytes;
        let bytes = &bytes[..bytes.len().min(max_bytes)];
        // Keep only the longest valid UTF-8 prefix.
        let end = match std::str::from_utf8(bytes) {
            Ok(_) => bytes.len(),
            Err(err) => err.valid_up_to(),
        };
        Ok((
            String::from_utf8_lossy(&bytes[..end]).into_owned(),
            truncated,
        ))
    }

    /// Read at most `max_lines`/`max_chars` starting at `start_line`.
    pub fn read_window(
        &self,
        path: &str,
        start_line: Option<usize>,
        max_lines: Option<usize>,
        max_chars: Option<usize>,
    ) -> Result<FileWindow, WorkspaceError> {
        let file = self.resolve_file(path)?;
        let bytes = std::fs::read(&file).map_err(|source| WorkspaceError::ReadFile {
            path: path.to_owned(),
            source,
        })?;
        let text = String::from_utf8_lossy(&bytes);
        let total_bytes = bytes.len();
        let total_lines = text.lines().count();
        let start_line = start_line.unwrap_or(1).max(1);
        let max_lines = max_lines
            .unwrap_or(DEFAULT_WINDOW_LINES)
            .clamp(1, MAX_WINDOW_LINES);
        let max_chars = max_chars
            .unwrap_or(DEFAULT_WINDOW_CHARS)
            .clamp(1, MAX_WINDOW_CHARS);

        let mut out = String::new();
        let mut out_chars = 0usize;
        let mut end_line = start_line.saturating_sub(1);
        let mut line_truncated = false;
        for (index, line) in text.lines().enumerate().skip(start_line - 1) {
            if index + 1 - start_line >= max_lines {
                break;
            }
            let line_no = index + 1;
            let separator = usize::from(!out.is_empty());
            let line_chars = line.chars().count();
            if out_chars + separator + line_chars > max_chars {
                if out.is_empty() {
                    // One pathological line (minified JSON, a data URI): keep
                    // its head and tell the caller to continue on the next
                    // line or use search.
                    let head: String = line.chars().take(max_chars).collect();
                    out.push_str(&head);
                    end_line = line_no;
                    line_truncated = true;
                }
                break;
            }
            if separator == 1 {
                out.push('\n');
                out_chars += 1;
            }
            out.push_str(line);
            out_chars += line_chars;
            end_line = line_no;
        }

        let truncated = end_line < total_lines || line_truncated;
        Ok(FileWindow {
            path: path.to_owned(),
            start_line,
            end_line,
            total_lines,
            total_bytes,
            text: out,
            truncated,
            next_start_line: (end_line < total_lines).then_some(end_line + 1),
            line_truncated,
        })
    }

    /// Structural outline: Markdown headings, Rust items, or the first
    /// non-empty lines when nothing recognizable is found.
    pub fn outline(&self, path: &str) -> Result<FileOutline, WorkspaceError> {
        let file = self.resolve_file(path)?;
        let bytes = std::fs::read(&file).map_err(|source| WorkspaceError::ReadFile {
            path: path.to_owned(),
            source,
        })?;
        let text = String::from_utf8_lossy(&bytes);
        let total_lines = text.lines().count();
        let mut entries = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if entries.len() >= MAX_OUTLINE_ENTRIES {
                break;
            }
            let trimmed = line.trim_start();
            let kind = if trimmed.starts_with('#') {
                Some("heading")
            } else if trimmed.starts_with("pub fn ")
                || trimmed.starts_with("fn ")
                || trimmed.starts_with("async fn ")
                || trimmed.starts_with("pub async fn ")
            {
                Some("fn")
            } else if trimmed.starts_with("pub struct ")
                || trimmed.starts_with("struct ")
                || trimmed.starts_with("pub enum ")
                || trimmed.starts_with("enum ")
                || trimmed.starts_with("pub trait ")
                || trimmed.starts_with("trait ")
                || trimmed.starts_with("impl ")
                || trimmed.starts_with("pub mod ")
                || trimmed.starts_with("mod ")
            {
                Some("item")
            } else {
                None
            };
            if let Some(kind) = kind {
                entries.push(OutlineEntry {
                    line: index + 1,
                    kind: kind.to_owned(),
                    text: trim_chars(trimmed, 240),
                });
            }
        }
        if entries.is_empty() {
            for (index, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                entries.push(OutlineEntry {
                    line: index + 1,
                    kind: "text".to_owned(),
                    text: trim_chars(line.trim(), 240),
                });
                if entries.len() >= 30 {
                    break;
                }
            }
        }
        Ok(FileOutline {
            path: path.to_owned(),
            total_lines,
            total_bytes: bytes.len(),
            truncated: entries.len() >= MAX_OUTLINE_ENTRIES,
            entries,
        })
    }

    /// Case-insensitive substring search, one hit per matching line.
    pub fn search(
        &self,
        path: &str,
        query: &str,
        max_hits: Option<usize>,
    ) -> Result<Vec<SearchHit>, WorkspaceError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(WorkspaceError::EmptyQuery);
        }
        let file = self.resolve_file(path)?;
        let bytes = std::fs::read(&file).map_err(|source| WorkspaceError::ReadFile {
            path: path.to_owned(),
            source,
        })?;
        let text = String::from_utf8_lossy(&bytes);
        let needle = query.to_lowercase();
        let max_hits = max_hits.unwrap_or(20).clamp(1, MAX_SEARCH_HITS);
        let hits = text
            .lines()
            .enumerate()
            .filter(|(_, line)| line.to_lowercase().contains(&needle))
            .take(max_hits)
            .map(|(index, line)| SearchHit {
                line: index + 1,
                text: trim_chars(line, 500),
            })
            .collect();
        Ok(hits)
    }

    /// Sorted entries of a directory inside the workspace.
    pub fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>, WorkspaceError> {
        let dir = self.resolve_dir(path)?;
        let mut entries = Vec::new();
        let read = std::fs::read_dir(&dir).map_err(|source| WorkspaceError::ListDir {
            path: path.to_owned(),
            source,
        })?;
        for entry in read.flatten() {
            if entries.len() >= MAX_DIR_ENTRIES {
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let relative = if path.trim().is_empty() {
                name.to_string_lossy().into_owned()
            } else {
                format!("{}/{}", path.trim_end_matches('/'), name.to_string_lossy())
            };
            entries.push(DirEntry {
                path: relative,
                is_dir: file_type.is_dir(),
                size: entry.metadata().map(|meta| meta.len()).unwrap_or(0),
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
        });
        Ok(entries)
    }

    fn resolve_file(&self, path: &str) -> Result<PathBuf, WorkspaceError> {
        let target = self.resolve(path)?;
        if !target.is_file() {
            return Err(WorkspaceError::NotAFile {
                path: path.to_owned(),
            });
        }
        Ok(target)
    }

    fn resolve_dir(&self, path: &str) -> Result<PathBuf, WorkspaceError> {
        let target = self.resolve(path)?;
        if !target.is_dir() {
            return Err(WorkspaceError::NotADirectory {
                path: path.to_owned(),
            });
        }
        Ok(target)
    }

    /// Resolve a workspace-relative path and reject escapes, including
    /// symlinks that point outside the root.
    fn resolve(&self, path: &str) -> Result<PathBuf, WorkspaceError> {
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
        let target =
            self.root
                .join(relative)
                .canonicalize()
                .map_err(|source| WorkspaceError::OpenPath {
                    path: path.to_owned(),
                    source,
                })?;
        if !target.starts_with(&self.root) {
            return Err(WorkspaceError::PathEscape {
                path: path.to_owned(),
            });
        }
        Ok(target)
    }
}

fn trim_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Create (if needed) and canonicalize a root directory.
fn canonical_root(root: &Path) -> Result<PathBuf, WorkspaceError> {
    std::fs::create_dir_all(root).map_err(|source| WorkspaceError::CreateRoot { source })?;
    root.canonicalize()
        .map_err(|source| WorkspaceError::OpenRoot { source })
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
///   (or the default root).
pub fn resolve_workspace(
    default_root: &Path,
    extra_roots: &[PathBuf],
    selector: &str,
) -> Result<PathBuf, WorkspaceError> {
    let selector = selector.trim();
    // Windows verbatim paths (`\\?\C:\…`) reject forward slashes, and the
    // console builds paths by joining a canonical root with `/subdir`.
    let normalized = selector.replace('/', std::path::MAIN_SEPARATOR_STR);
    let selector = normalized.as_str();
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

    fn temp_workspace() -> Workspace {
        let root = std::env::temp_dir().join(format!(
            "bicycle-llm-workspace-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Workspace::open(root).unwrap()
    }

    #[test]
    fn windows_continue_through_a_file() {
        let workspace = temp_workspace();
        let body = (1..=200)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(workspace.root().join("big.txt"), body).unwrap();

        let first = workspace
            .read_window("big.txt", None, Some(40), None)
            .unwrap();
        assert_eq!(first.start_line, 1);
        assert_eq!(first.end_line, 40);
        assert_eq!(first.total_lines, 200);
        assert!(first.truncated);
        assert_eq!(first.next_start_line, Some(41));

        let second = workspace
            .read_window("big.txt", first.next_start_line, Some(40), None)
            .unwrap();
        assert_eq!(second.start_line, 41);
        assert_eq!(second.end_line, 80);

        let last = workspace
            .read_window("big.txt", Some(190), Some(40), None)
            .unwrap();
        assert_eq!(last.end_line, 200);
        assert!(!last.truncated);
        assert_eq!(last.next_start_line, None);
    }

    #[test]
    fn path_escapes_and_missing_files_are_rejected() {
        let workspace = temp_workspace();
        assert!(matches!(
            workspace.read_window("../secret", None, None, None),
            Err(WorkspaceError::PathEscape { .. })
        ));
        assert!(matches!(
            workspace.read_window("missing.txt", None, None, None),
            Err(WorkspaceError::OpenPath { .. })
        ));
        assert!(matches!(
            workspace.outline(""),
            Err(WorkspaceError::NotAFile { .. })
        ));
    }

    #[test]
    fn outline_and_search_help_navigate() {
        let workspace = temp_workspace();
        std::fs::write(
            workspace.root().join("notes.md"),
            "# Title\nintro\n## Usage\nrun it\n\n```rust\nfn main() {}\n```\n",
        )
        .unwrap();
        let outline = workspace.outline("notes.md").unwrap();
        assert_eq!(outline.total_lines, 8);
        assert!(outline.entries.iter().any(|entry| entry.text == "# Title"));
        assert!(outline.entries.iter().any(|entry| entry.text == "## Usage"));

        let hits = workspace.search("notes.md", "usage", None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 3);
        assert!(workspace.search("notes.md", "  ", None).is_err());
    }

    #[test]
    fn listing_is_sorted_with_directories_first() {
        let workspace = temp_workspace();
        std::fs::write(workspace.root().join("a.txt"), "a").unwrap();
        std::fs::create_dir(workspace.root().join("zdir")).unwrap();
        let entries = workspace.list_dir("").unwrap();
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].path, "zdir");
        assert_eq!(entries[1].path, "a.txt");
    }

    #[test]
    fn free_helpers_share_the_same_sandbox_rules() {
        let root = temp_workspace();
        let extra = temp_workspace();
        std::fs::create_dir_all(root.root().join("docs")).unwrap();
        std::fs::write(root.root().join("a.txt"), "年假 10 天").unwrap();
        std::fs::write(root.root().join("docs").join("b.md"), "bb").unwrap();

        assert_eq!(
            read_text(root.root(), "a.txt").unwrap().content,
            "年假 10 天"
        );
        assert!(resolve_file(root.root(), "../x").is_err());
        assert!(resolve_dir(root.root(), "new/sub").unwrap().is_dir());
        assert!(root.root().join("new/sub").is_dir());

        let files = list(root.root(), 10).unwrap();
        assert!(files.iter().any(|file| file.path == "a.txt"));
        assert!(files.iter().any(|file| file.path == "docs/b.md"));
        assert_eq!(list(root.root(), 1).unwrap().len(), 1);

        let dirs = list_dirs(root.root(), 10).unwrap();
        assert!(dirs.iter().any(|dir| dir == "docs"));
        assert!(dirs.iter().any(|dir| dir.is_empty()));

        let authorized = authorize_external_root(extra.root().to_str().unwrap()).unwrap();
        assert_eq!(authorized, extra.root().canonicalize().unwrap());
        assert!(authorize_external_root("").is_err());
        assert!(authorize_external_root("relative/path").is_err());

        let selected = resolve_workspace(
            root.root(),
            std::slice::from_ref(&authorized),
            authorized.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(selected, authorized);
        assert!(resolve_workspace(root.root(), &[], root.root().to_str().unwrap()).is_ok());
    }
}
