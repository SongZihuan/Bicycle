//! Sandboxed file access for the agent.
//!
//! Files are never returned whole to a small model. [`Workspace::read_window`]
//! returns a bounded line window with a continuation cursor,
//! [`Workspace::outline`] gives a cheap map of a file, and
//! [`Workspace::search`] finds the lines worth reading.

use std::{
    io::{self, Read, Write},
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

/// Maximum size of a single writable text file (256 KiB).
pub const MAX_WRITE_FILE_BYTES: usize = 256 * 1024;
/// Maximum `content` / `new_text` payload per single write tool call.
pub const MAX_WRITE_CALL_BYTES: usize = 128 * 1024;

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
    #[error(
        "路径 {path:?} 位于依赖或构建产物目录（{matched}）内，已被自动忽略以保护上下文；请查看业务源码目录"
    )]
    IgnoredPath { path: String, matched: String },
}

/// Default ignore patterns written into a new `.bicycleignore` file.
///
/// Gitignore-style syntax: `name/` for directories, `*`/`?` globs, `!` negation,
/// `#` comments. Keeps huge dependency / build trees away from small models.
pub const DEFAULT_IGNORE_PATTERNS: &[&str] = &[
    ".git/",
    ".svn/",
    ".hg/",
    "node_modules/",
    "bower_components/",
    "target/",
    "build/",
    "dist/",
    ".next/",
    ".nuxt/",
    ".cache/",
    ".turbo/",
    ".parcel-cache/",
    "coverage/",
    "Pods/",
    "DerivedData/",
    ".gradle/",
    ".dart_tool/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "site-packages/",
    "vendor/",
    "*.min.js",
    "*.map",
];

/// Backward-compatible directory-name view of the built-in directory defaults.
pub const IGNORED_DIR_NAMES: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    "node_modules",
    "bower_components",
    "target",
    "build",
    "dist",
    ".next",
    ".nuxt",
    ".cache",
    ".turbo",
    ".parcel-cache",
    "coverage",
    "Pods",
    "DerivedData",
    ".gradle",
    ".dart_tool",
    ".venv",
    "venv",
    "__pycache__",
    "site-packages",
    "vendor",
];

/// Whether a single directory name is one of the built-in defaults.
pub fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIR_NAMES
        .iter()
        .any(|ignored| ignored.eq_ignore_ascii_case(name))
}

/// Ignore config filename auto-created inside the workspace root.
pub const IGNORE_FILE_NAME: &str = ".bicycleignore";
/// Standard AI rules file auto-loaded (and auto-created when missing).
pub const AGENTS_FILE_NAME: &str = "AGENTS.md";
/// Fallback singular variant also recognised when reading existing rules.
pub const AGENT_FILE_ALT_NAME: &str = "AGENT.md";
/// Max file size read for AGENTS.md (guards against multi-MB rule files).
const MAX_AGENTS_FILE_BYTES: usize = 64 * 1024;

/// Default small-model rules template written to `AGENTS.md` when none exists.
pub const DEFAULT_AGENTS_RULES: &str = r#"<!--
# 工作区助手规则（AGENTS.md）

本文件会被自动读取并作为 AI 助手的工作规则；取消注释、写入正文保存后即生效。
本注释块里的内容不会被注入模型上下文（默认 0 token 开销）。

你可以参考下面的写法，按项目需要修改后去掉外层注释或另起正文段落：

## 示例规则
- 优先在业务源码目录工作，不要修改依赖或构建产物目录。
- 修改已有文件前先读原文，再做精确替换，不要凭记忆编造代码。
- 回答保持简洁，引用文件时带上相对路径。
-->
"#;

/// Workspace-level configuration: active filter rules + AI rules for prompts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceConfig {
    /// Gitignore-style patterns (from `.bicycleignore`).
    pub ignore_patterns: Vec<String>,
    /// Markdown rules injected into the agent's system prompt (from AGENTS.md).
    pub agents_rules: String,
    /// Token budget cap applied when injecting `agents_rules` into prompts.
    pub agents_rules_max_tokens: usize,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            ignore_patterns: DEFAULT_IGNORE_PATTERNS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            agents_rules: DEFAULT_AGENTS_RULES.to_owned(),
            agents_rules_max_tokens: 800,
        }
    }
}

impl WorkspaceConfig {
    /// Load workspace config from disk, auto-creating `.bicycleignore` and
    /// `AGENTS.md` from `defaults` when they do not already exist. Existing
    /// files are never overwritten.
    pub fn load_or_create(root: &Path, defaults: Self) -> Self {
        let ignore_path = root.join(IGNORE_FILE_NAME);
        let ignore_patterns = if ignore_path.exists() {
            std::fs::read_to_string(&ignore_path)
                .map(|text| parse_pattern_lines(&text))
                .unwrap_or_else(|_| defaults.ignore_patterns.clone())
        } else {
            let body = render_default_ignore_file(&defaults.ignore_patterns);
            let _ = std::fs::write(&ignore_path, body);
            defaults.ignore_patterns.clone()
        };

        let agents_primary = root.join(AGENTS_FILE_NAME);
        let agents_alt = root.join(AGENT_FILE_ALT_NAME);
        let agents_rules = if agents_primary.exists() {
            read_bounded_to_string(&agents_primary).unwrap_or_else(|| defaults.agents_rules.clone())
        } else if agents_alt.exists() {
            read_bounded_to_string(&agents_alt).unwrap_or_else(|| defaults.agents_rules.clone())
        } else {
            let _ = std::fs::write(&agents_primary, &defaults.agents_rules);
            defaults.agents_rules.clone()
        };

        Self {
            ignore_patterns,
            agents_rules,
            agents_rules_max_tokens: defaults.agents_rules_max_tokens,
        }
    }

    fn compiled_rules(&self) -> Vec<IgnoreRule> {
        self.ignore_patterns
            .iter()
            .filter_map(|line| IgnoreRule::parse(line))
            .collect()
    }
}

/// Remove `<!-- ... -->` blocks so commented examples never reach the model.
fn strip_html_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start + 4..].find("-->") {
            Some(end_rel) => rest = &rest[start + 4 + end_rel + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn read_bounded_to_string(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    if text.len() > MAX_AGENTS_FILE_BYTES {
        let mut end = MAX_AGENTS_FILE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Some(text[..end].to_owned())
    } else {
        Some(text)
    }
}

fn parse_pattern_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

fn render_default_ignore_file(patterns: &[String]) -> String {
    let mut out = String::from(
        "# Bicycle 工作区文件过滤规则（gitignore 风格，自动忽略匹配项）\n\
         # 每行一条：目录以 / 结尾（如 node_modules/），文件通配用 * / ?，! 开头表示不忽略。\n\
         # 命中规则的路径不会被列目录/目录树展示，也不允许 AI 工具读取或写入。\n\
         # 修改后对后续新打开的工作区（或重建的会话上下文）立即生效。\n\n",
    );
    for p in patterns {
        out.push_str(p);
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone)]
struct IgnoreRule {
    raw: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
    pattern: String,
}

impl IgnoreRule {
    fn parse(line: &str) -> Option<Self> {
        let mut text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            return None;
        }
        let negated = text.starts_with('!');
        if negated {
            text = text[1..].trim_start();
        }
        let dir_only = text.ends_with('/');
        text = text.trim_end_matches('/');
        let anchored = text.starts_with('/') || text.contains('/');
        text = text.trim_start_matches('/');
        if text.is_empty() {
            return None;
        }
        Some(Self {
            raw: line.trim().to_owned(),
            negated,
            dir_only,
            anchored,
            pattern: text.to_owned(),
        })
    }

    fn matches(&self, rel: &str, is_dir: bool) -> bool {
        let owned: Vec<String> = Path::new(rel)
            .components()
            .filter_map(|c| match c {
                Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if owned.is_empty() {
            return false;
        }
        let components: Vec<&str> = owned.iter().map(String::as_str).collect();
        let last = components.len() - 1;
        if self.anchored {
            let pat_segs: Vec<&str> = self.pattern.split('/').filter(|s| !s.is_empty()).collect();
            if pat_segs.is_empty() || pat_segs.len() > components.len() {
                return false;
            }
            for (i, seg) in pat_segs.iter().enumerate() {
                if !glob_match(seg, components[i]) {
                    return false;
                }
            }
            if self.dir_only && pat_segs.len() == components.len() && !is_dir {
                return false;
            }
            return true;
        }
        for (i, comp) in components.iter().enumerate() {
            if glob_match(&self.pattern, comp) && (!self.dir_only || i < last || is_dir) {
                return true;
            }
        }
        false
    }
}

/// Glob matcher supporting `*` (any run) and `?` (single char) within one segment.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut star_t) = (None, 0usize);
    while t < txt.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == txt[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = Some(p);
            p += 1;
            star_t = t;
        } else if let Some(s) = star {
            p = s + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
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
    config: WorkspaceConfig,
    ignore_rules: Vec<IgnoreRule>,
}

impl Workspace {
    /// Open (creating when missing) a workspace root with default configuration,
    /// auto-creating `.bicycleignore` and `AGENTS.md` when absent.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, WorkspaceError> {
        Self::open_with_config(root, WorkspaceConfig::default())
    }

    /// Open a workspace using `defaults` as template/defaults for missing files
    /// and in-memory config. Existing config files on disk always win.
    pub fn open_with_config(
        root: impl Into<PathBuf>,
        defaults: WorkspaceConfig,
    ) -> Result<Self, WorkspaceError> {
        let root = canonical_root(&root.into())?;
        let config = WorkspaceConfig::load_or_create(&root, defaults);
        let ignore_rules = config.compiled_rules();
        Ok(Self {
            root,
            config,
            ignore_rules,
        })
    }

    /// Current effective workspace configuration.
    pub fn config(&self) -> &WorkspaceConfig {
        &self.config
    }

    /// Replace configuration at runtime (does not rewrite config files).
    pub fn set_config(&mut self, config: WorkspaceConfig) {
        self.ignore_rules = config.compiled_rules();
        self.config = config;
    }

    /// Re-read `.bicycleignore` and `AGENTS.md` / `AGENT.md` from disk without
    /// overwriting caller settings for missing files. Active agents call this
    /// after `/init` so new rules take effect on the next turn immediately.
    pub fn reload_config(&mut self) {
        let defaults = WorkspaceConfig {
            ignore_patterns: DEFAULT_IGNORE_PATTERNS
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect(),
            agents_rules: DEFAULT_AGENTS_RULES.to_owned(),
            agents_rules_max_tokens: self.config.agents_rules_max_tokens,
        };
        self.set_config(WorkspaceConfig::load_or_create(&self.root, defaults));
    }

    /// Active AI rules from AGENTS.md (empty when AGENTS.md is intentionally blank).
    pub fn ai_rules(&self) -> &str {
        &self.config.agents_rules
    }

    /// AGENTS.md rules truncated to `agents_rules_max_tokens` for prompt injection.
    pub fn ai_rules_for_prompt(&self) -> String {
        let max_tokens = self.config.agents_rules_max_tokens;
        let cleaned = strip_html_comments(&self.config.agents_rules);
        if max_tokens == 0 || cleaned.trim().is_empty() {
            return String::new();
        }
        let mut used = 0usize;
        let mut out = String::new();
        for line in cleaned.lines().map(str::trim_end) {
            if line.trim().is_empty() && out.is_empty() {
                continue;
            }
            let cost = crate::context::estimate_tokens(line) + 2;
            if used + cost > max_tokens {
                out.push_str("\n…（规则过长已按 token 预算截断）");
                break;
            }
            used += cost;
            out.push_str(line);
            out.push('\n');
        }
        out.trim().to_owned()
    }

    /// Whether a workspace-relative path is ignored by active `.bicycleignore`
    /// rules. Supports `!` re-inclusion (last matching pattern wins).
    pub fn is_ignored(&self, rel: &str) -> bool {
        let is_dir = self.root.join(rel).is_dir();
        self.is_ignored_with_hint(rel, is_dir)
    }

    fn is_ignored_with_hint(&self, rel: &str, is_dir: bool) -> bool {
        if rel.trim().is_empty() || rel.trim() == "." {
            return false;
        }
        let mut ignored = false;
        for rule in &self.ignore_rules {
            if rule.matches(rel, is_dir) {
                ignored = !rule.negated;
            }
        }
        ignored
    }

    fn ensure_allowed(&self, path: &str) -> Result<(), WorkspaceError> {
        if path.trim().is_empty() || path.trim() == "." {
            return Ok(());
        }
        let is_dir = self.root.join(path).is_dir();
        let mut matched: Option<&str> = None;
        for rule in &self.ignore_rules {
            if rule.matches(path, is_dir) {
                matched = if rule.negated {
                    None
                } else {
                    Some(rule.raw.as_str())
                };
            }
        }
        if let Some(rule) = matched {
            return Err(WorkspaceError::IgnoredPath {
                path: path.to_owned(),
                matched: rule.to_owned(),
            });
        }
        Ok(())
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
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let base = path.trim().trim_end_matches('/');
            let relative = if base.is_empty() || base == "." {
                name_str.to_string()
            } else {
                format!("{base}/{name_str}")
            };
            if self.is_ignored_with_hint(&relative, file_type.is_dir()) {
                continue;
            }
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

    /// Create or overwrite a UTF-8 text file inside the workspace (or append).
    ///
    /// Returns a short receipt for the model context — never the file body.
    pub fn write_text(&self, path: &str, content: &str, append: bool) -> Result<String, String> {
        let path = path.trim();
        if content.len() > MAX_WRITE_CALL_BYTES {
            return Err(format!(
                "单次写入内容过长（{} 字节，上限 {} 字节）。请先 write_file 写入前半部分，再多次 write_file(append=true) 分段追加。",
                content.len(),
                MAX_WRITE_CALL_BYTES
            ));
        }
        let target = self.resolve_write_target(path)?;
        let existed = target.exists();
        if append {
            if existed {
                let current_len = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0) as usize;
                if current_len.saturating_add(content.len()) > MAX_WRITE_FILE_BYTES {
                    return Err(format!(
                        "追加后文件将超过 {} KB 上限，请改用 edit_file 局部修改。",
                        MAX_WRITE_FILE_BYTES / 1024
                    ));
                }
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&target)
                .map_err(|err| format!("打开文件 {path} 失败：{err}"))?;
            file.write_all(content.as_bytes())
                .and_then(|()| file.flush())
                .map_err(|err| format!("追加写入 {path} 失败：{err}"))?;
        } else {
            atomic_write(&target, content.as_bytes())
                .map_err(|err| format!("写入文件 {path} 失败：{err}"))?;
        }
        let bytes = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
        let lines = content.lines().count();
        let action = if append {
            "已追加写入"
        } else if existed {
            "已覆盖写入"
        } else {
            "已新建文件"
        };
        Ok(format!(
            "{action} {path}（本次写入 {} 字节 / {lines} 行，当前文件共 {bytes} 字节）",
            content.len()
        ))
    }

    /// Exact substring replacement — far more reliable for small models than
    /// unified diffs or line-number offsets.
    pub fn edit_text(
        &self,
        path: &str,
        old_text: &str,
        new_text: &str,
        replace_all: bool,
    ) -> Result<String, String> {
        let path = path.trim();
        if old_text.is_empty() {
            return Err("edit_file 的 old_text 不能为空。修改已有文件请先用 read_file 复制精确原文片段；新建文件请用 write_file。".to_owned());
        }
        if old_text.len() > MAX_WRITE_CALL_BYTES || new_text.len() > MAX_WRITE_CALL_BYTES {
            return Err(format!(
                "old_text / new_text 单次不能超过 {} KB，请拆成多个小片段分别 edit_file。",
                MAX_WRITE_CALL_BYTES / 1024
            ));
        }
        let target = self.resolve_write_target(path)?;
        if !target.exists() {
            return Err(format!(
                "文件 {path} 不存在，无法 edit_file。新建文件请改用 write_file(path=..., content=...)。"
            ));
        }
        let original = std::fs::read_to_string(&target)
            .map_err(|err| format!("读取 {path} 失败（仅支持 UTF-8 文本文件）：{err}"))?;
        let count = original.matches(old_text).count();
        if count == 0 {
            let hint = if original.contains(old_text.trim()) {
                "（提示：文件中存在与 old_text 仅首尾空白不同的内容，请精确包含缩进与换行。）"
            } else {
                ""
            };
            return Err(format!(
                "在 {path} 中没有找到与 old_text 完全一致的文本{hint}。请先用 read_file(path=\"{path}\", start_line=...) 查看对应行，逐字复制包含缩进的连续原文后再 edit_file。"
            ));
        }
        if count > 1 && !replace_all {
            return Err(format!(
                "old_text 在 {path} 中出现了 {count} 次，无法确定改哪一处。请在 old_text 中多带前后几行上下文使其唯一，或确认要全部替换时传 replace_all=true。"
            ));
        }
        if old_text == new_text {
            return Ok(format!("未修改 {path}：old_text 与 new_text 完全相同。"));
        }
        let updated =
            original.replacen(old_text, new_text, if replace_all { usize::MAX } else { 1 });
        if updated.len() > MAX_WRITE_FILE_BYTES {
            return Err(format!(
                "修改后文件将超过 {} KB 上限，已放弃写入（原文件未变）。请分小步修改。",
                MAX_WRITE_FILE_BYTES / 1024
            ));
        }
        atomic_write(&target, updated.as_bytes())
            .map_err(|err| format!("保存 {path} 失败：{err}"))?;
        let total_lines = updated.lines().count();
        let snippet = edit_preview(&original, &updated, old_text, new_text);
        Ok(format!(
            "已修改 {path}（替换 {} 处，文件共 {total_lines} 行）。修改片段：\n{snippet}",
            if replace_all { count } else { 1 },
        ))
    }

    /// Bounded, indented directory tree (skips dot-files and symlink dirs).
    pub fn list_tree(&self, path: &str, max_depth: usize) -> Result<String, String> {
        self.ensure_allowed(path).map_err(|err| err.to_string())?;
        let dir = resolve_dir(&self.root, path.trim())
            .map_err(|err| format!("无法查看目录 {path}：{err}"))?;
        let depth_limit = max_depth.clamp(1, 6);
        let mut lines = Vec::new();
        let mut budget = 200usize;
        let label = if path.trim().is_empty() || path.trim() == "." {
            ".".to_owned()
        } else {
            path.trim().trim_end_matches('/').to_owned()
        };
        lines.push(format!("{label}/"));
        self.collect_tree(&dir, 1, depth_limit, &mut lines, &mut budget);
        Ok(lines.join("\n"))
    }

    fn collect_tree(
        &self,
        dir: &Path,
        depth: usize,
        max_depth: usize,
        lines: &mut Vec<String>,
        budget: &mut usize,
    ) {
        if *budget == 0 {
            return;
        }
        let Ok(read) = std::fs::read_dir(dir) else {
            lines.push("（无法读取该目录）".to_owned());
            return;
        };
        let mut entries: Vec<_> = read.flatten().collect();
        entries.sort_by_key(|entry| {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            (!is_dir, entry.file_name())
        });
        for entry in entries {
            if *budget == 0 {
                lines.push("…（已截断，更多内容请用 list_dir 指定子目录查看）".to_owned());
                return;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let entry_rel = entry
                .path()
                .strip_prefix(&self.root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.clone());
            if self.is_ignored_with_hint(&entry_rel, file_type.is_dir()) {
                continue;
            }
            *budget -= 1;
            let indent = "  ".repeat(depth);
            if file_type.is_symlink() {
                lines.push(format!("{indent}{name} ->（符号链接，跳过）"));
            } else if file_type.is_dir() {
                lines.push(format!("{indent}{name}/"));
                if depth < max_depth {
                    self.collect_tree(&entry.path(), depth + 1, max_depth, lines, budget);
                }
            } else {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                lines.push(format!("{indent}{name} ({size}B)"));
            }
        }
    }

    /// Create a directory (and any missing parents); idempotent.
    pub fn make_dir(&self, path: &str) -> Result<String, String> {
        let path = path.trim();
        if path.is_empty() || path == "." {
            return Ok("工作区根目录已存在，无需创建。".to_owned());
        }
        self.ensure_allowed(path).map_err(|err| err.to_string())?;
        resolve_dir(&self.root, path).map_err(|err| format!("无法创建目录 {path}：{err}"))?;
        Ok(format!("目录已就绪：{path}"))
    }

    /// Move or rename a file / directory inside the workspace (atomic rename).
    pub fn move_path(&self, from: &str, to: &str, overwrite: bool) -> Result<String, String> {
        let from = from.trim();
        let to = to.trim();
        for (label, value) in [("from", from), ("to", to)] {
            if value.is_empty() || value == "." {
                return Err(format!(
                    "{label} 不能是工作区根目录（空字符串或 \".\"），请指定具体子路径。"
                ));
            }
        }
        validate_relative(from)
            .map_err(|_| format!("源路径 {from} 不合法：禁止 .. 与绝对路径。"))?;
        self.ensure_allowed(from).map_err(|err| err.to_string())?;
        let raw_src = self.root.join(from);
        let meta = std::fs::symlink_metadata(&raw_src)
            .map_err(|_| format!("源路径 {from} 不存在，无法移动（可用 list_dir 确认路径）。"))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{from} 是符号链接，move_file 不支持移动符号链接。"));
        }
        let src = if meta.is_dir() {
            resolve_dir(&self.root, from).map_err(|err| format!("源目录 {from} 无法访问：{err}"))?
        } else {
            resolve_file(&self.root, from)
                .map_err(|err| format!("源文件 {from} 无法访问：{err}"))?
        };
        let target = self.resolve_write_target(to)?;
        if target == src {
            return Ok(format!("{from} 与 {to} 是同一个位置，未做移动。"));
        }
        if src.is_dir() && target.starts_with(&src) {
            return Err(format!("不能把目录 {from} 移动到它自己的子目录 {to} 里。"));
        }
        if target.exists() {
            if target.is_dir() {
                return Err(format!(
                    "目标目录 {to} 已存在。为避免覆盖或合并混乱，请换一个新的目录名。"
                ));
            }
            if !overwrite {
                return Err(format!(
                    "目标文件 {to} 已存在。确认要覆盖时请传 overwrite=true，或换一个目标文件名。"
                ));
            }
        }
        if std::fs::rename(&src, &target).is_err() {
            // Cross-device fallback for files only.
            if !src.is_file() {
                return Err(format!(
                    "移动 {from} 到 {to} 失败：跨设备目录移动不受支持。"
                ));
            }
            std::fs::copy(&src, &target)
                .and_then(|_| std::fs::remove_file(&src))
                .map_err(|err| format!("移动 {from} 到 {to} 失败：{err}"))?;
        }
        let kind = if target.is_dir() { "目录" } else { "文件" };
        Ok(format!("已将{kind} {from} 移动为 {to}"))
    }

    /// Delete a single file or an EMPTY directory. Never recursive: non-empty
    /// directories are refused so a small model cannot wipe a workspace.
    pub fn delete_entry(&self, path: &str) -> Result<String, String> {
        let path = path.trim();
        if path.is_empty() || path == "." {
            return Err(
                "拒绝删除工作区根目录；delete_file 只能删除具体的文件或空目录。".to_owned(),
            );
        }
        self.ensure_allowed(path).map_err(|err| err.to_string())?;
        let joined = self.root.join(path);
        let meta = std::fs::symlink_metadata(&joined)
            .map_err(|_| format!("{path} 不存在，无需删除（可用 list_dir 查看现有文件）。"))?;
        let target = if meta.is_dir() {
            resolve_dir(&self.root, path).map_err(|err| format!("目录 {path} 无法访问：{err}"))?
        } else {
            resolve_file(&self.root, path).map_err(|err| format!("文件 {path} 无法访问：{err}"))?
        };
        if target.is_dir() {
            let mut entries =
                std::fs::read_dir(&target).map_err(|err| format!("读取目录 {path} 失败：{err}"))?;
            if entries.next().is_some() {
                return Err(format!(
                    "目录 {path} 非空，已拒绝删除。本助手不支持递归删除目录；如确需清理，请先用 list_dir 查看内容并逐个确认删除文件。"
                ));
            }
            std::fs::remove_dir(&target).map_err(|err| format!("删除空目录 {path} 失败：{err}"))?;
            Ok(format!("已删除空目录 {path}"))
        } else {
            let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
            std::fs::remove_file(&target).map_err(|err| format!("删除文件 {path} 失败：{err}"))?;
            Ok(format!(
                "已删除文件 {path}（{size} 字节，不可恢复，后续请勿再引用）"
            ))
        }
    }

    fn resolve_write_target(&self, path: &str) -> Result<PathBuf, String> {
        if path.is_empty() {
            return Err(
                "path 不能为空，请填写工作区内的相对文件路径（例如 notes.txt）。".to_owned(),
            );
        }
        validate_relative(path).map_err(|_| {
            format!("路径 {path:?} 不合法：只允许工作区内的相对路径，禁止 .. 与绝对路径。")
        })?;
        self.ensure_allowed(path).map_err(|err| err.to_string())?;
        let rel = Path::new(path);
        let file_name = rel
            .file_name()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("{path} 不是有效的文件名。"))?;
        let parent_rel = rel
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let parent = resolve_dir(&self.root, &parent_rel)
            .map_err(|err| format!("无法准备工作区目录 {parent_rel}：{err}"))?;
        let joined = parent.join(file_name);
        // Existing target (including symlinks) must resolve inside the root.
        if std::fs::symlink_metadata(&joined).is_ok() {
            let canon = joined
                .canonicalize()
                .map_err(|err| format!("无法解析目标文件 {path}：{err}"))?;
            if !canon.starts_with(&self.root) {
                return Err(format!("路径 {path} 指向工作区之外，已拒绝写入。"));
            }
            if !canon.is_file() {
                return Err(format!("{path} 不是普通文件，无法写入。"));
            }
            return Ok(canon);
        }
        Ok(joined)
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
        self.ensure_allowed(path)?;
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

/// Write via a sibling temp file then rename, so a failed write never leaves
/// half a file behind.
fn atomic_write(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".bicycle-write-{}-{stamp}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Some platforms refuse rename over an existing file.
            let copied = std::fs::write(target, bytes);
            let _ = std::fs::remove_file(&tmp);
            copied
        }
    }
}

/// Compact before/after preview bounded to ~600 chars so context stays small.
fn edit_preview(original: &str, updated: &str, old_text: &str, new_text: &str) -> String {
    let pos = original.find(old_text).unwrap_or(0);
    let byte_pos = pos.min(original.len());
    let line_start = original[..byte_pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut start_idx = line_start;
    for _ in 0..2 {
        start_idx = original[..start_idx.saturating_sub(1)]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
    }
    let after_start = pos + new_text.len();
    let line_end = updated[after_start.min(updated.len())..]
        .find('\n')
        .map(|i| after_start + i + 1)
        .unwrap_or(updated.len());
    let end_pos = updated[line_end.min(updated.len())..]
        .split_inclusive('\n')
        .take(2)
        .map(str::len)
        .sum::<usize>()
        + line_end;
    let slice = &updated[start_idx.min(updated.len())..end_pos.min(updated.len())];
    let mut out: String = slice.chars().take(600).collect();
    if slice.chars().count() > 600 {
        out.push('…');
    }
    out.trim_end().to_owned()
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

    #[test]
    fn write_text_creates_dirs_appends_and_guards_paths() {
        let ws = temp_workspace();
        let msg = ws.write_text("notes/sub/a.txt", "第一行\n", false).unwrap();
        assert!(msg.contains("已新建文件"), "{msg}");
        let msg = ws.write_text("notes/sub/a.txt", "第二行\n", true).unwrap();
        assert!(msg.contains("已追加"), "{msg}");
        assert_eq!(
            ws.read_text("notes/sub/a.txt", 4096).unwrap().0,
            "第一行\n第二行\n"
        );
        // Overwrite with empty content is allowed.
        ws.write_text("notes/sub/a.txt", "", false).unwrap();
        assert_eq!(ws.read_text("notes/sub/a.txt", 100).unwrap().0, "");

        assert!(ws.write_text("../outside.txt", "bad", false).is_err());
        assert!(ws.write_text("/tmp/absolute.txt", "bad", false).is_err());
        assert!(!ws.root().parent().unwrap().join("outside.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_text_refuses_symlink_escape_outside_root() {
        let ws = temp_workspace();
        let outside = temp_workspace();
        let secret = outside.root().join("secret.txt");
        std::fs::write(&secret, "untouched").unwrap();
        std::os::unix::fs::symlink(&secret, ws.root().join("link.txt")).unwrap();
        assert!(ws.write_text("link.txt", "pwned", false).is_err());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "untouched");

        // A symlinked directory pointing outside the workspace is also refused.
        std::os::unix::fs::symlink(outside.root(), ws.root().join("linkdir")).unwrap();
        assert!(ws.write_text("linkdir/new.txt", "pwned", false).is_err());
        assert!(!outside.root().join("new.txt").exists());
    }

    #[test]
    fn edit_text_requires_unique_exact_match_and_supports_delete() {
        let ws = temp_workspace();
        ws.write_text("a.txt", "foo = 1\nbar = foo\nbaz = 2\n", false)
            .unwrap();

        // Missing file gives a pointer to write_file instead of failing cryptically.
        let err = ws.edit_text("missing.txt", "x", "y", false).unwrap_err();
        assert!(err.contains("write_file"), "{err}");

        // Zero matches: actionable read_file guidance.
        let err = ws
            .edit_text("a.txt", "qux = 3", "qux = 4", false)
            .unwrap_err();
        assert!(err.contains("read_file"), "{err}");
        assert_eq!(
            ws.read_text("a.txt", 1000).unwrap().0,
            "foo = 1\nbar = foo\nbaz = 2\n"
        );

        // Ambiguous multi-match: must not modify unless replace_all=true.
        let err = ws.edit_text("a.txt", "foo", "qux", false).unwrap_err();
        assert!(
            err.contains("2") && err.contains("replace_all=true"),
            "{err}"
        );
        let msg = ws.edit_text("a.txt", "foo", "qux", true).unwrap();
        assert!(msg.contains("替换 2 处"), "{msg}");
        assert_eq!(
            ws.read_text("a.txt", 1000).unwrap().0,
            "qux = 1\nbar = qux\nbaz = 2\n"
        );

        // Empty new_text deletes the matched block cleanly.
        ws.edit_text("a.txt", "baz = 2\n", "", false).unwrap();
        assert_eq!(
            ws.read_text("a.txt", 1000).unwrap().0,
            "qux = 1\nbar = qux\n"
        );
        assert!(ws.edit_text("a.txt", "", "x", false).is_err());
    }

    #[test]
    fn directory_tree_mkdir_move_and_delete_are_safe_and_non_recursive() {
        let ws = temp_workspace();
        ws.make_dir("src/components").unwrap();
        assert!(ws.root().join("src/components").is_dir());
        ws.write_text("src/main.rs", "fn main() {}\n", false)
            .unwrap();
        ws.write_text("src/components/a.rs", "mod a;\n", false)
            .unwrap();

        let tree = ws.list_tree("", 3).unwrap();
        assert!(tree.contains("src/"), "{tree}");
        assert!(tree.contains("components/"), "{tree}");
        assert!(tree.contains("main.rs"), "{tree}");
        // Dot entries are skipped.
        std::fs::write(ws.root().join(".hidden"), "x").unwrap();
        assert!(!ws.list_tree("", 2).unwrap().contains(".hidden"));

        // Rename a file via move_file semantics.
        ws.move_path("src/components/a.rs", "src/components/b.rs", false)
            .unwrap();
        assert!(!ws.root().join("src/components/a.rs").exists());
        assert!(ws.root().join("src/components/b.rs").exists());
        // Refuse overwrite unless asked, and refuse non-existent source without creating it.
        assert!(
            ws.move_path("src/main.rs", "src/components/b.rs", false)
                .is_err()
        );
        assert!(ws.move_path("does-not-exist", "ghost", false).is_err());
        assert!(!ws.root().join("does-not-exist").exists());
        assert!(!ws.root().join("ghost").exists());

        // Delete refuses non-empty dirs and workspace root; allows file & empty dir.
        assert!(ws.delete_entry("src").is_err());
        assert!(ws.delete_entry("").is_err());
        ws.delete_entry("src/components/b.rs").unwrap();
        assert!(ws.delete_entry("src/components").is_ok());
        assert!(ws.delete_entry("src/main.rs").is_ok());
        assert!(ws.delete_entry("src").is_ok());
        assert!(ws.root().exists());
    }

    #[test]
    fn ignored_dependency_and_build_dirs_are_filtered_from_all_tools() {
        let ws = temp_workspace();
        std::fs::create_dir_all(ws.root().join("node_modules/dep")).unwrap();
        std::fs::create_dir_all(ws.root().join(".git/objects")).unwrap();
        std::fs::create_dir_all(ws.root().join("target/debug")).unwrap();
        std::fs::write(ws.root().join("node_modules/dep/index.js"), "junk").unwrap();
        std::fs::write(ws.root().join("build.rs"), "fn main() {}\n").unwrap(); // file named build.rs must NOT be ignored!
        std::fs::write(ws.root().join("main.rs"), "fn main() {}\n").unwrap();

        // list_dir and list_tree never show them, but show normal source files.
        let entries = ws.list_dir("").unwrap();
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert!(
            paths.contains(&"main.rs") && paths.contains(&"build.rs"),
            "{paths:?}"
        );
        assert!(
            !paths.contains(&"node_modules")
                && !paths.contains(&".git")
                && !paths.contains(&"target"),
            "{paths:?}"
        );
        let tree = ws.list_tree("", 4).unwrap();
        assert!(
            !tree.contains("node_modules") && !tree.contains(".git") && !tree.contains("target"),
            "{tree}"
        );

        // Pointing any tool AT an ignored dir (or a file inside one) is refused with a clear reason.
        assert!(ws.list_dir("node_modules").is_err());
        assert!(ws.list_tree(".git", 2).is_err());
        assert!(ws.outline("node_modules/dep/index.js").is_err());
        assert!(ws.read_text("node_modules/dep/index.js", 100).is_err());
        assert!(
            ws.read_window("target/debug/dep", None, None, None)
                .is_err()
        );

        // Write/edit/mkdir/move/delete into ignored directories are all refused.
        assert!(ws.write_text("node_modules/evil.js", "bad", false).is_err());
        assert!(
            ws.edit_text("node_modules/dep/index.js", "junk", "worse", false)
                .is_err()
        );
        assert!(ws.make_dir("node_modules/newdir").is_err());
        assert!(ws.move_path("main.rs", "dist/main.rs", false).is_err());
        assert!(
            !ws.root().join("dist").exists(),
            "move must not create target dir inside ignored dirs"
        );
        assert!(
            ws.move_path("node_modules/dep/index.js", "src/index.js", false)
                .is_err()
        );
        assert!(ws.delete_entry("node_modules/dep/index.js").is_err());
        assert!(ws.root().join("node_modules/dep/index.js").exists());
        assert!(
            ws.delete_entry("build.rs").is_ok(),
            "normal files with 'build' in the name still work"
        );
    }

    #[test]
    fn bicycleignore_custom_rules_apply_everywhere_and_ui_helpers_stay_unfiltered() {
        let root = std::env::temp_dir().join(format!(
            "bicycle-ignore-cfg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // Seed pre-existing AGENTS.md (must never be overwritten).
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("AGENTS.md"), "- 自定义项目规则XYZ\n").unwrap();
        let ws = Workspace::open(&root).unwrap();
        assert!(root.join(".bicycleignore").is_file());
        assert_eq!(ws.ai_rules(), "- 自定义项目规则XYZ\n");
        assert!(ws.is_ignored("node_modules/a.js"), "defaults active");

        // User edits .bicycleignore with custom gitignore-like patterns.
        std::fs::write(
            root.join(".bicycleignore"),
            "# custom rules\ngenerated/\n*.log\n!important.log\n/root_only/\nsecret?.txt\n",
        )
        .unwrap();
        let ws = Workspace::open(&root).unwrap();
        assert!(
            !ws.is_ignored("node_modules/a.js"),
            "editing .bicycleignore replaces defaults"
        );

        std::fs::create_dir_all(root.join("generated")).unwrap();
        std::fs::create_dir_all(root.join("sub/root_only")).unwrap();
        std::fs::write(root.join("app.log"), "log line\n").unwrap();
        std::fs::write(root.join("important.log"), "keep me\n").unwrap();
        std::fs::write(root.join("secret1.txt"), "s3cr3t\n").unwrap();
        std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();

        let names: Vec<String> = ws
            .list_dir("")
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert!(
            !names.contains(&"app.log".into())
                && !names.contains(&"generated".into())
                && !names.contains(&"secret1.txt".into()),
            "{names:?}"
        );
        assert!(
            names.contains(&"important.log".into()) && names.contains(&"main.rs".into()),
            "{names:?}"
        );
        let tree = ws.list_tree("", 3).unwrap();
        assert!(
            !tree.contains("app.log") && !tree.contains("secret1.txt"),
            "{tree}"
        );

        // Read/search/outline/write/move/mkdir/delete all honour rules.
        assert!(ws.read_window("app.log", None, None, None).is_err());
        assert!(ws.read_window("important.log", None, None, None).is_ok());
        assert!(ws.search("secret1.txt", "s3cr3t", None).is_err());
        assert!(ws.write_text("generated/a.txt", "x", false).is_err());
        assert!(ws.write_text("root_only/a.txt", "x", false).is_err());
        assert!(
            ws.write_text("sub/root_only/a.txt", "x", false).is_ok(),
            "anchored /root_only/ must not match sub/root_only"
        );
        assert!(ws.make_dir("generated/nested").is_err());
        assert!(ws.move_path("main.rs", "generated/out.rs", false).is_err());
        assert!(ws.delete_entry("app.log").is_err());
        assert!(root.join("app.log").exists());

        // Runtime config replacement via set_config also recompiles rules immediately.
        let mut cfg = ws.config().clone();
        cfg.ignore_patterns = vec!["*.log".into()];
        let mut ws_mut = ws;
        ws_mut.set_config(cfg);
        assert!(ws_mut.is_ignored("app.log") && !ws_mut.is_ignored("main.rs"));

        // Console UI free helper can still read ignored files for human preview.
        assert_eq!(read_text(&root, "app.log").unwrap().content, "log line\n");
    }

    #[test]
    fn singular_agent_md_fallback_is_read_when_agents_md_missing() {
        let ws = temp_workspace();
        let _ = std::fs::remove_file(ws.root().join("AGENTS.md"));
        std::fs::write(ws.root().join("AGENT.md"), "单数文件名规则").unwrap();
        let ws2 = Workspace::open(ws.root()).unwrap();
        assert_eq!(ws2.ai_rules(), "单数文件名规则");
    }

    #[test]
    fn ai_rules_prompt_budget_truncation_and_comment_stripping() {
        let ws = temp_workspace();
        std::fs::write(
            ws.root().join("AGENTS.md"),
            "<!--\n隐藏规则关键词HIDDEN\n-->\n有效规则第一行\n有效规则第二行\n",
        )
        .unwrap();
        let mut ws = Workspace::open(ws.root()).unwrap();
        let mut cfg = ws.config().clone();
        cfg.agents_rules_max_tokens = 16;
        ws.set_config(cfg);
        let prompt_rules = ws.ai_rules_for_prompt();
        assert!(prompt_rules.contains("有效规则第一行"), "{prompt_rules}");
        assert!(!prompt_rules.contains("HIDDEN"), "{prompt_rules}");
        assert!(prompt_rules.contains("截断"), "{prompt_rules}");
    }
}
