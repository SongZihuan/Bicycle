//! `/init` workspace rule generation.
//!
//! Small on-device models are unreliable at exploring an unfamiliar repository
//! through many tool rounds. Instead we scan project facts deterministically
//! (filtered tree + manifest scripts/commands), ask the model for **one** plain
//! Markdown draft, and fall back to a fact-based template when the model fails
//! or returns envelope JSON / gibberish.

use crate::{
    provider::{ChatProvider, CompletionRequest, Message, Usage},
    workspace::{AGENT_FILE_ALT_NAME, AGENTS_FILE_NAME, Workspace},
};

/// Maximum characters of an existing file snippet read into the briefing.
const MAX_MANIFEST_BYTES: usize = 4096;
/// Maximum characters of generated `AGENTS.md` content.
const MAX_AGENTS_MD_CHARS: usize = 6000;

/// Result of running `/init` in a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitAgentsReport {
    /// Workspace-relative file written (or checked).
    pub path: String,
    /// Human-readable summary shown to the user as the assistant reply.
    pub text: String,
    /// Whether `AGENTS.md` was created or overwritten.
    pub changed: bool,
    /// Whether the model draft was used (`false` means deterministic fallback
    /// or skipped).
    pub used_model: bool,
    /// Whether generation was skipped because substantial rules already exist
    /// and `force` was not passed.
    pub skipped_existing: bool,
    /// Token usage of the optional drafting call.
    pub usage: Usage,
}

/// Parse `/init` slash command arguments.
///
/// Returns `Some(force)` for `/init`, `/init force`, `/init --force`, `/init -f`
/// and `None` for unrelated input.
pub fn parse_init_command(input: &str) -> Option<bool> {
    let trimmed = input.trim();
    if trimmed == "/init" {
        return Some(false);
    }
    let rest = trimmed.strip_prefix("/init")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let args: Vec<&str> = rest.split_whitespace().collect();
    match args.as_slice() {
        [] => Some(false),
        [flag]
            if matches!(
                *flag,
                "force" | "--force" | "-f" | "覆盖" | "强制" | "强制覆盖"
            ) =>
        {
            Some(true)
        }
        _ => None,
    }
}

struct ProjectScan {
    briefing: String,
    stacks: Vec<String>,
    tree: String,
    commands: Vec<String>,
    manifests_found: Vec<String>,
    readme_excerpt: String,
}

fn read_root_excerpt(workspace: &Workspace, name: &str, max_chars: usize) -> Option<String> {
    let raw = std::fs::read_to_string(workspace.root().join(name)).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let out: String = trimmed.chars().take(max_chars).collect();
    Some(out)
}

fn scan_project(workspace: &Workspace) -> ProjectScan {
    let tree = workspace
        .list_tree(".", 2)
        .unwrap_or_else(|_| "(无法列出目录树)".to_owned());
    let tree_brief: String = tree
        .lines()
        .take(70)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(1800)
        .collect();

    let mut commands = Vec::new();
    let mut stacks = Vec::new();
    let mut manifests_found = Vec::new();
    let mut manifest_notes = Vec::new();

    if let Some(cargo) = read_root_excerpt(workspace, "Cargo.toml", MAX_MANIFEST_BYTES) {
        manifests_found.push("Cargo.toml");
        stacks.push("Rust / Cargo".to_owned());
        commands.extend([
            "cargo build".to_owned(),
            "cargo test".to_owned(),
            "cargo clippy".to_owned(),
        ]);
        let pkg_name = cargo
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("name") && line.contains('='))
            .map(|line| {
                line.trim_start_matches("name")
                    .trim_start_matches('=')
                    .trim()
                    .to_owned()
            });
        let is_workspace = cargo.contains("[workspace]");
        manifest_notes.push(format!(
            "Cargo.toml{} {}",
            pkg_name
                .map(|n| format!("（包名 {n}）"))
                .unwrap_or_default(),
            if is_workspace {
                "为 workspace 多 crate 工程"
            } else {
                "为单包工程"
            }
        ));
    }

    if let Some(pkg_raw) = read_root_excerpt(workspace, "package.json", MAX_MANIFEST_BYTES) {
        manifests_found.push("package.json");
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&pkg_raw) {
            let runner = if workspace.root().join("pnpm-lock.yaml").exists() {
                "pnpm"
            } else if workspace.root().join("yarn.lock").exists() {
                "yarn"
            } else if workspace.root().join("bun.lockb").exists() {
                "bun"
            } else {
                "npm"
            };
            stacks.push(format!("JavaScript/TypeScript（包管理器 {runner}）"));
            let name = value.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if !name.is_empty() {
                manifest_notes.push(format!("package.json 包名 {name}"));
            }
            if let Some(scripts) = value.get("scripts").and_then(|v| v.as_object()) {
                let mut lines = Vec::new();
                for key in [
                    "dev",
                    "start",
                    "build",
                    "test",
                    "lint",
                    "typecheck",
                    "check",
                ] {
                    if let Some(cmd) = scripts.get(key).and_then(|v| v.as_str()) {
                        let cmd_short: String = cmd.chars().take(100).collect();
                        lines.push(format!("  - {key}: {cmd_short}"));
                        let invoke = match (runner, key) {
                            ("npm", "test") => "npm test".to_owned(),
                            ("npm", _) => format!("npm run {key}"),
                            ("yarn", "start" | "build" | "test") => format!("yarn {key}"),
                            (_, _) => format!("{runner} run {key}"),
                        };
                        commands.push(invoke);
                    }
                }
                if !lines.is_empty() {
                    manifest_notes.push(format!("package.json scripts:\n{}", lines.join("\n")));
                }
            }
        }
    }

    if let Some(gomod) = read_root_excerpt(workspace, "go.mod", 2048) {
        manifests_found.push("go.mod");
        stacks.push("Go".to_owned());
        commands.push("go build ./...".to_owned());
        commands.push("go test ./...".to_owned());
        if let Some(module_line) = gomod
            .lines()
            .find(|l| l.trim_start().starts_with("module "))
        {
            manifest_notes.push(module_line.trim().to_owned());
        }
    }

    for py_file in ["pyproject.toml", "requirements.txt", "setup.py"] {
        if let Some(content) = read_root_excerpt(workspace, py_file, 2048) {
            manifests_found.push(py_file);
            stacks.push("Python".to_owned());
            commands.push("pytest".to_owned());
            if py_file == "pyproject.toml" {
                let first = content.lines().take(12).collect::<Vec<_>>().join("\n");
                manifest_notes.push(format!("pyproject.toml 片段:\n{first}"));
            }
            break;
        }
    }

    if let Some(makefile) = read_root_excerpt(workspace, "Makefile", 3000)
        .or_else(|| read_root_excerpt(workspace, "makefile", 3000))
    {
        manifests_found.push("Makefile");
        let targets: Vec<String> = makefile
            .lines()
            .filter_map(|line| {
                let target = line.split(':').next()?.trim();
                if !line.starts_with('\t')
                    && line.contains(':')
                    && !target.is_empty()
                    && target
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    Some(target.to_owned())
                } else {
                    None
                }
            })
            .take(8)
            .collect();
        if !targets.is_empty() {
            commands.push(format!("make {}", targets[0]));
            manifest_notes.push(format!("Makefile 目标: {}", targets.join(", ")));
        }
    }

    commands.dedup();
    let readme_excerpt = read_root_excerpt(workspace, "README.md", 500).unwrap_or_default();

    let mut briefing = String::new();
    if !stacks.is_empty() {
        briefing.push_str(&format!("技术栈: {}\n", stacks.join("；")));
    }
    if !manifest_notes.is_empty() {
        briefing.push_str(&format!("清单信息:\n{}\n", manifest_notes.join("\n")));
    }
    if !commands.is_empty() {
        let listed = commands
            .iter()
            .map(|cmd| format!("`{cmd}`"))
            .collect::<Vec<_>>()
            .join("、");
        briefing.push_str(&format!("已核实的常用命令: {listed}\n"));
    }
    if !readme_excerpt.is_empty() {
        briefing.push_str(&format!("README 摘要:\n{readme_excerpt}\n"));
    }
    briefing.push_str(&format!(
        "\n目录结构（已忽略依赖与构建目录）:\n{tree_brief}\n"
    ));

    ProjectScan {
        briefing,
        stacks,
        tree: tree_brief,
        commands,
        manifests_found: manifests_found.iter().map(|s| (*s).to_owned()).collect(),
        readme_excerpt,
    }
}

fn clean_model_draft(raw: &str) -> Option<String> {
    let mut text = raw.trim();
    for fence in ["```markdown", "```md", "```"] {
        if let Some(rest) = text.strip_prefix(fence) {
            text = rest.trim_start();
            break;
        }
    }
    if let Some(rest) = text.strip_suffix("```") {
        text = rest.trim_end();
    }
    if text.starts_with('{')
        || text.contains("\"action\"")
        || text.contains("\"tool_calls\"")
        || text.chars().count() < 40
    {
        return None;
    }
    if !text.contains("##") {
        return None;
    }
    let truncated: String = text.chars().take(MAX_AGENTS_MD_CHARS).collect();
    Some(truncated)
}

fn render_fallback_agents_md(scan: &ProjectScan) -> String {
    let overview = if scan.manifests_found.is_empty() {
        "当前目录未发现标准工程清单文件，请结合下方目录结构理解项目组织。".to_owned()
    } else {
        let tech = if scan.stacks.is_empty() {
            String::new()
        } else {
            format!("技术栈：{}。", scan.stacks.join("；"))
        };
        format!("工程清单：{}。{tech}", scan.manifests_found.join("、"))
    };
    let readme_part = if scan.readme_excerpt.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nREADME 摘要：\n> {}",
            scan.readme_excerpt.replace('\n', "\n> ")
        )
    };
    let commands_section = if scan.commands.is_empty() {
        "- 未发现预置构建脚本；修改前先确认项目使用的构建工具，不要臆造命令。".to_owned()
    } else {
        scan.commands
            .iter()
            .map(|cmd| format!("- `{cmd}`"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "# AGENTS.md\n\n## 项目概览\n{overview}{readme_part}\n\n## 目录结构\n```text\n{tree}\n```\n\n## 构建与测试命令\n{commands}\n\n## 编码与协作约定\n- 先阅读相关文件再用小步精确修改，避免无必要地整文件重写。\n- 修改代码后优先运行上方已有的构建或测试命令验证；失败时先定位再改，不要盲目重试。\n- `node_modules`、`target`、`build`、`dist`、`.git` 等依赖或产物目录已被忽略，不要读取或改动。\n- 只做完成当前任务所需的最小改动，不擅自删除文件或执行破坏性操作。\n",
        overview = overview,
        readme_part = readme_part,
        tree = scan.tree,
        commands = commands_section,
    )
}

/// Generate (or check) `AGENTS.md` in `workspace`.
///
/// - `AGENTS.md` absent or containing only HTML comments (the auto-created
///   default template) -> write immediately.
/// - Existing substantive rules and `!force` -> leave untouched and explain.
/// - `force` -> overwrite `AGENTS.md`.
pub async fn generate_agents_md(
    provider: &impl ChatProvider,
    workspace: &mut Workspace,
    max_tokens: u32,
    force: bool,
) -> Result<InitAgentsReport, String> {
    if !force {
        let existing = workspace.ai_rules_for_prompt();
        if !existing.trim().is_empty() {
            let alt_note = if !workspace.root().join(AGENTS_FILE_NAME).exists()
                && workspace.root().join(AGENT_FILE_ALT_NAME).exists()
            {
                "（当前生效的是 `AGENT.md`）"
            } else {
                ""
            };
            return Ok(InitAgentsReport {
                path: AGENTS_FILE_NAME.to_owned(),
                text: format!(
                    "工作区已存在包含有效规则的 `AGENTS.md`{alt_note}，为避免覆盖你的自定义内容，本次未修改。\n\n如需重新扫描项目并覆盖生成，请发送 `/init force`。"
                ),
                changed: false,
                used_model: false,
                skipped_existing: true,
                usage: Usage::default(),
            });
        }
    }

    let had_rules = !workspace.ai_rules_for_prompt().trim().is_empty();
    let scan = scan_project(workspace);

    let system = "你是代码仓库规则编写助手。根据给定的项目扫描事实输出一份精简的中文 AGENTS.md。\n\
        要求：纯 Markdown，不要代码围栏，不要输出 JSON，不要解释过程。\n\
        使用这些二级标题：## 项目概览、## 目录结构、## 构建与测试命令、## 编码与协作约定。\n\
        只使用事实中出现的技术栈与命令，不要编造命令；总长度控制在 400 字以内，目录结构可用简短列表概括。";
    let request = CompletionRequest {
        model: provider.model().to_owned(),
        messages: vec![
            Message::system(system),
            Message::user(format!(
                "项目扫描简报：\n{}\n请直接输出 AGENTS.md 正文。",
                scan.briefing
            )),
        ],
        max_tokens: max_tokens.clamp(256, 800),
        temperature: 0.2,
        stop: Vec::new(),
        grammar_gbnf: None,
    };

    let mut usage = Usage::default();
    let draft = match provider.complete(request).await {
        Ok(completion) => {
            usage = completion.usage;
            if completion.finish == crate::provider::FinishReason::Length {
                None
            } else {
                clean_model_draft(&completion.text)
            }
        }
        Err(_) => None,
    };
    let used_model = draft.is_some();
    let content = draft.unwrap_or_else(|| render_fallback_agents_md(&scan));

    workspace
        .write_text(AGENTS_FILE_NAME, &content, false)
        .map_err(|err| format!("写入 {AGENTS_FILE_NAME} 失败：{err}"))?;
    workspace.reload_config();

    let headline = if !had_rules {
        format!(
            "已自动创建 `{AGENTS_FILE_NAME}`（来源：{source}），新规则已立即在当前会话生效。",
            source = if used_model {
                "项目扫描 + 模型整理"
            } else {
                "本地项目扫描模板"
            }
        )
    } else {
        format!(
            "已更新 `{AGENTS_FILE_NAME}`（来源：{source}），新规则已立即在当前会话生效。",
            source = if used_model {
                "项目扫描 + 模型整理"
            } else {
                "本地项目扫描模板"
            }
        )
    };

    Ok(InitAgentsReport {
        path: AGENTS_FILE_NAME.to_owned(),
        text: format!(
            "{headline}\n如需按最新项目结构重新生成，可发送 `/init force`。\n\n---\n\n{content}"
        ),
        changed: true,
        used_model,
        skipped_existing: false,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use super::*;
    use crate::{
        agent::{Agent, AgentOptions},
        context::{ContextBudget, SegmentKind},
        provider::{Completion, FinishReason, ProviderError},
    };

    struct StubProvider {
        replies: Mutex<VecDeque<Result<String, ProviderError>>>,
        requests: Mutex<Vec<CompletionRequest>>,
    }

    impl StubProvider {
        fn with(items: Vec<Result<String, ProviderError>>) -> Self {
            Self {
                replies: Mutex::new(items.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    impl ChatProvider for StubProvider {
        fn model(&self) -> &str {
            "stub"
        }

        async fn complete(&self, request: CompletionRequest) -> Result<Completion, ProviderError> {
            self.requests.lock().unwrap().push(request);
            let text =
                self.replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Err(ProviderError::Api {
                        status: 500,
                        message: "no scripted reply".to_owned(),
                    }))?;
            Ok(Completion {
                text,
                usage: Usage::new(42, 18),
                finish: FinishReason::Stop,
            })
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-init-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn parse_init_command_handles_force_and_rejects_others() {
        assert_eq!(parse_init_command("/init"), Some(false));
        assert_eq!(parse_init_command("  /init  "), Some(false));
        assert_eq!(parse_init_command("/init force"), Some(true));
        assert_eq!(parse_init_command("/init --force"), Some(true));
        assert_eq!(parse_init_command("/init -f"), Some(true));
        assert_eq!(parse_init_command("/initx"), None);
        assert_eq!(parse_init_command("/init unknown"), None);
        assert_eq!(parse_init_command("请帮我 init"), None);
    }

    #[tokio::test]
    async fn init_creates_rules_from_cleaned_draft_and_refreshes_live_prompt() {
        let dir = temp_dir("draft");
        let workspace = Workspace::open(&dir).unwrap();
        assert!(
            workspace.ai_rules_for_prompt().is_empty(),
            "default template is comments only"
        );

        let draft = "# 项目规则\n\n## 项目概览\ndemo-core Rust 库。\n\n## 构建与测试命令\n- `cargo test`\n\n## 编码与协作约定\n- 小步修改并跑测试。";
        let provider = StubProvider::with(vec![Ok(format!("```markdown\n{draft}\n```"))]);
        let mut agent = Agent::new(
            provider,
            workspace,
            AgentOptions {
                budget: ContextBudget::new(4096, 512),
                ..AgentOptions::default()
            },
        );

        let report = agent.init_agents_md("/init", false).await.unwrap();
        assert!(report.changed && report.used_model && !report.skipped_existing);
        assert_eq!(report.usage.prompt_tokens, 42);
        let on_disk = std::fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert_eq!(on_disk.trim(), draft);
        assert!(!on_disk.contains("```"));

        let sys_texts: Vec<&str> = agent
            .context()
            .segments()
            .filter(|s| s.pinned && s.kind == SegmentKind::System)
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(sys_texts.len(), 1);
        assert!(sys_texts[0].contains("工作区规则"));
        assert!(sys_texts[0].contains("demo-core Rust 库"));
        assert_eq!(agent.workspace().ai_rules().trim(), draft);

        let has_user_cmd = agent
            .context()
            .segments()
            .any(|s| s.kind == SegmentKind::User && s.text == "/init");
        assert!(has_user_cmd);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn init_skips_existing_rules_without_force_and_overwrites_with_force() {
        let dir = temp_dir("protect");
        std::fs::write(dir.join("AGENTS.md"), "# 手写规则\n绝不能泄露密钥。\n").unwrap();
        let workspace = Workspace::open(&dir).unwrap();
        let provider = StubProvider::with(vec![Ok(
            "# 新规则\n\n## 项目概览\n新生成的规则内容。\n\n## 构建与测试命令\n- cargo test"
                .to_owned(),
        )]);

        // Access provider through agent after checking skip via generate_agents_md directly.
        let mut ws = workspace;
        let skipped = generate_agents_md(&provider, &mut ws, 512, false)
            .await
            .unwrap();
        assert!(skipped.skipped_existing && !skipped.changed);
        assert_eq!(provider.call_count(), 0, "skip must not spend model tokens");
        assert!(
            std::fs::read_to_string(dir.join("AGENTS.md"))
                .unwrap()
                .contains("手写规则")
        );

        let mut agent = Agent::new(
            provider,
            ws,
            AgentOptions {
                budget: ContextBudget::new(4096, 512),
                ..AgentOptions::default()
            },
        );
        let forced = agent.init_agents_md("/init force", true).await.unwrap();
        assert!(forced.changed && !forced.skipped_existing);
        assert!(
            std::fs::read_to_string(dir.join("AGENTS.md"))
                .unwrap()
                .contains("新生成的规则内容")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn init_falls_back_to_scanned_template_on_provider_error_or_json() {
        for bad_reply in [
            Err(ProviderError::Api {
                status: 503,
                message: "offline".to_owned(),
            }),
            Ok("{\"action\":\"final\",\"content\":\"我不能生成\"}".to_owned()),
        ] {
            let dir = temp_dir("fallback");
            let workspace = Workspace::open(&dir).unwrap();
            let provider = StubProvider::with(vec![bad_reply]);
            let mut ws = workspace;
            let report = generate_agents_md(&provider, &mut ws, 512, false)
                .await
                .unwrap();
            assert!(report.changed && !report.used_model);
            let content = std::fs::read_to_string(dir.join("AGENTS.md")).unwrap();
            assert!(
                content.contains("cargo test"),
                "scanned real command in fallback: {content}"
            );
            assert!(
                content.contains("lib.rs") && content.contains("src/"),
                "scanned tree in fallback: {content}"
            );
            assert!(
                content.contains("demo-core") || content.contains("Rust"),
                "stack in fallback: {content}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
