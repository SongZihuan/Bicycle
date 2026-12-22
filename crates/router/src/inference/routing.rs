//! Small-model task routing.
//!
//! A request that asks for `"model": "auto"` is first labeled by a short,
//! cheap generation on the configured classifier model (GBNF-constrained to
//! one intent label), and the label is then mapped to the model that runs the
//! request. When the classifier is not configured or cannot be reached, a
//! deterministic keyword heuristic labels the request instead, so routing
//! never blocks on the small model being online.
//!
//! This sits above [`crate::control::nodes::scheduler`]: the policy picks the *model*, and the
//! scheduler still places the generation on a capable, healthy worker.

use std::time::Duration;

use bicycle_protocol::v1::{ChatMessage, GenerateRequest, SamplingParams};

use crate::inference::InferenceContext;
use crate::{
    config::RoutingConfig,
    inference::{
        chat::{self, PumpEvent},
        tools::{Envelope, ToolChoice, ToolSpec, parse_envelope},
    },
};
/// Sentinel model id that opts a request into routing.
pub const AUTO_MODEL: &str = "auto";

/// Labels the classifier may return. Rules may map any of them.
pub const INTENTS: [&str; 6] = [
    "small_talk",
    "kb_question",
    "tool_use",
    "long_context",
    "code",
    "other",
];

/// One-line meaning of an intent, used in the classifier prompt.
fn intent_description(intent: &str) -> &'static str {
    match intent {
        "small_talk" => "寒暄、闲聊、不需要查资料",
        "kb_question" => "询问文档、制度或知识库中的事实",
        "tool_use" => "需要读写文件或调用外部工具",
        "long_context" => "需要阅读、总结或推理很长的文本",
        "code" => "写代码、调试、命令行操作",
        _ => "其他请求",
    }
}

/// What routing decided for one request.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RoutingDecision {
    pub intent: String,
    pub model: String,
    /// Worker the rule prefers, when it names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// `slm` when the classifier model labeled the request, `heuristic` when
    /// the keyword fallback did.
    pub classifier: &'static str,
    /// Time spent labeling, milliseconds.
    pub classifier_ms: f64,
}

/// Resolve the model for a request.
///
/// A concrete model id passes through untouched (`Ok(None)`). `"auto"` is
/// labeled and mapped through the rules; an error means routing was disabled,
/// no rule matched and no `default_model` is configured, or the request could
/// not be labeled. Callers turn that into a structured 400.
/// Why `"auto"` model routing failed.
#[derive(Debug, thiserror::Error)]
pub enum RoutingError {
    #[error("model {AUTO_MODEL:?} needs [routing] enabled = true")]
    Disabled,
    #[error("no routing rule matches intent {intent:?} and no default_model is set")]
    NoRuleMatch { intent: String },
}

pub async fn resolve(
    ctx: &InferenceContext,
    user_text: &str,
    requested_model: &str,
) -> Result<Option<RoutingDecision>, RoutingError> {
    if requested_model != AUTO_MODEL {
        return Ok(None);
    }
    let config = &ctx.config.routing;
    if !config.enabled {
        return Err(RoutingError::Disabled);
    }
    let started = std::time::Instant::now();
    let (intent, classifier) = classify(ctx, user_text).await;
    let (model, device) =
        choose_route(config, &intent).ok_or_else(|| RoutingError::NoRuleMatch {
            intent: intent.clone(),
        })?;
    Ok(Some(RoutingDecision {
        intent,
        model: model.to_owned(),
        device: device.map(str::to_owned),
        classifier,
        classifier_ms: started.elapsed().as_secs_f64() * 1000.0,
    }))
}

/// First rule matching `intent` (model + optional node), else the default.
fn choose_route<'a>(config: &'a RoutingConfig, intent: &str) -> Option<(&'a str, Option<&'a str>)> {
    config
        .rules
        .iter()
        .find(|rule| rule.intent == intent && !rule.model.is_empty())
        .map(|rule| (rule.model.as_str(), rule.device.as_deref()))
        .or_else(|| {
            (!config.default_model.is_empty()).then_some((config.default_model.as_str(), None))
        })
}

/// Label `text` with the SLM when possible, else the heuristic.
async fn classify(ctx: &InferenceContext, text: &str) -> (String, &'static str) {
    match classify_with_slm(ctx, text).await {
        Some(intent) => (intent, "slm"),
        None => (heuristic_intent(text), "heuristic"),
    }
}

/// Ask the classifier model for one label.
///
/// Returns `None` on any failure (model not installed, timeout, unparseable
/// output): routing falls back to the heuristic instead of failing the request.
async fn classify_with_slm(ctx: &InferenceContext, text: &str) -> Option<String> {
    let config = &ctx.config.routing;
    if config.classifier_model.trim().is_empty() {
        return None;
    }
    let output = run_short_generation(
        ctx,
        "route-classifier",
        &config.classifier_model,
        vec![
            ChatMessage {
                role: "system".to_owned(),
                content: classifier_prompt(),
            },
            ChatMessage {
                role: "user".to_owned(),
                content: truncate_chars(text.trim(), 600),
            },
        ],
        SamplingParams {
            temperature: 0.0,
            top_p: 1.0,
            top_k: 1,
            repeat_penalty: 1.0,
            seed: 0,
            max_tokens: config.classifier_max_tokens.clamp(1, 16),
        },
        intent_grammar(),
        Duration::from_secs(config.classifier_timeout_secs.max(1)),
    )
    .await?;
    parse_intent(&output)
}

/// Let the tool-selector model pick the first tool of an `auto_execute_tools`
/// request, so the executor model starts with the tool result in context.
///
/// Returns the raw envelope text and the parsed envelope; `None` means the
/// selector is disabled or failed and the executor should decide itself.
pub async fn select_tool(
    ctx: &InferenceContext,
    session_id: &str,
    messages: &[ChatMessage],
    specs: &[ToolSpec],
) -> Option<(String, Envelope)> {
    let config = &ctx.config.routing;
    let model = if config.tool_selector_model.trim().is_empty() {
        config.classifier_model.trim()
    } else {
        config.tool_selector_model.trim()
    };
    if model.is_empty() || specs.is_empty() {
        return None;
    }
    let output = run_short_generation(
        ctx,
        "route-tool-selector",
        model,
        recent_messages(messages),
        SamplingParams {
            temperature: 0.0,
            top_p: 1.0,
            top_k: 1,
            repeat_penalty: 1.0,
            seed: 0,
            max_tokens: config.tool_selector_max_tokens.clamp(16, 512),
        },
        crate::inference::grammar::tool_envelope_grammar(specs, &ToolChoice::Auto),
        Duration::from_secs(config.tool_selector_timeout_secs.max(1)),
    )
    .await?;
    let envelope = parse_envelope(&output)?;
    tracing::debug!(
        target: "bicycle::routing",
        session = session_id,
        "tool selector finished"
    );
    Some((output, envelope))
}

/// Keep the leading message (the tool protocol prompt) plus the last few
/// turns: tool selection must stay a short, low-latency prompt.
fn recent_messages(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let skip = messages.len().saturating_sub(4);
    messages
        .iter()
        .enumerate()
        .filter(|(index, _)| *index == 0 || *index >= skip)
        .map(|(_, message)| message.clone())
        .collect()
}

/// One short constrained generation; `None` on any failure.
///
/// Shared by intent classification and tool selection: both are small-model
/// calls whose failure must never fail the request.
async fn run_short_generation(
    ctx: &InferenceContext,
    session_id: &str,
    model: &str,
    messages: Vec<ChatMessage>,
    sampling: SamplingParams,
    grammar: String,
    deadline: Duration,
) -> Option<String> {
    let request = GenerateRequest {
        session_id: session_id.to_owned(),
        model_id: model.to_owned(),
        messages,
        sampling: Some(sampling),
        grammar_gbnf: grammar,
        chat_template_override: String::new(),
    };
    let dispatched = tokio::time::timeout(deadline, chat::dispatch_chat(ctx, session_id, &request))
        .await
        .ok()?
        .ok()?;
    let mut generation = dispatched.generation;
    let ttft = Duration::from_secs(ctx.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(ctx.config.api.token_timeout_secs);
    let mut output = String::new();
    loop {
        let timeout = if output.is_empty() {
            ttft
        } else {
            token_timeout
        };
        match chat::next_event(&mut generation, timeout).await {
            PumpEvent::Token(token) => output.push_str(&token),
            PumpEvent::Finished { .. } => break,
            PumpEvent::Started { .. } => {}
            PumpEvent::Failed { .. } | PumpEvent::Timeout | PumpEvent::Disconnected => {
                return None;
            }
        }
    }
    Some(output)
}

/// Short prompt: the taxonomy plus the user's last sentence.
fn classifier_prompt() -> String {
    let mut prompt =
        String::from("你是请求分类器。只输出一个标签，不要解释，不要标点。\n可选标签：\n");
    for intent in INTENTS {
        prompt.push_str(&format!("- {intent}：{}\n", intent_description(intent)));
    }
    prompt.push_str("根据用户最后一句话选择最合适的一个标签。");
    prompt
}

/// GBNF that allows exactly one intent label plus trailing whitespace.
fn intent_grammar() -> String {
    let choices = INTENTS
        .iter()
        .map(|intent| format!("\"{intent}\""))
        .collect::<Vec<_>>()
        .join(" | ");
    format!("root ::= ({choices}) ws\nws ::= [ \\t\\n]*\n")
}

/// Exact label match; anything else is a classifier failure.
fn parse_intent(text: &str) -> Option<String> {
    let text = text.trim();
    INTENTS
        .iter()
        .find(|intent| **intent == text)
        .map(|intent| (*intent).to_owned())
}

/// Deterministic fallback used when no SLM is available.
///
/// Order matters: length first (a long prompt is a long-context task whatever
/// it says), then code, then file/tool verbs, then knowledge-base terms.
fn heuristic_intent(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "other".to_owned();
    }
    let lower = text.to_lowercase();
    if text.chars().count() > 2000 {
        return "long_context".to_owned();
    }
    if lower.contains("```")
        || [
            "cargo ",
            "git ",
            "报错",
            "编译",
            "debug",
            "函数",
            "代码",
            "stack trace",
        ]
        .iter()
        .any(|keyword| lower.contains(keyword))
    {
        return "code".to_owned();
    }
    if [
        ".txt",
        ".md",
        ".toml",
        ".json",
        ".rs",
        ".py",
        ".csv",
        "文件",
        "读取",
        "写入",
        "保存到",
        "打开",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
    {
        return "tool_use".to_owned();
    }
    if [
        "年假",
        "报销",
        "制度",
        "手册",
        "文档",
        "知识库",
        "规定",
        "政策",
        "流程",
        "多少",
        "几天",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
        || text.ends_with('？')
        || text.ends_with('?')
    {
        return "kb_question".to_owned();
    }
    "small_talk".to_owned()
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::choose_route;
    use super::classifier_prompt;
    use super::intent_grammar;
    use super::parse_intent;
    use super::recent_messages;
    use super::*;
    use crate::config::RoutingConfig;
    use bicycle_protocol::v1::ChatMessage;

    fn config() -> RoutingConfig {
        RoutingConfig {
            enabled: true,
            default_model: "large".into(),
            rules: vec![crate::config::RoutingRule {
                intent: "small_talk".into(),
                model: "small".into(),
                device: Some("phone-1".into()),
            }],
            ..RoutingConfig::default()
        }
    }

    #[test]
    fn heuristic_covers_the_common_shapes() {
        assert_eq!(heuristic_intent("你好呀"), "small_talk");
        assert_eq!(heuristic_intent("年假有几天？"), "kb_question");
        assert_eq!(heuristic_intent("帮我读一下 notes.txt"), "tool_use");
        assert_eq!(heuristic_intent("cargo test 报错怎么修"), "code");
        assert_eq!(
            heuristic_intent(&"很长的一段话".repeat(500)),
            "long_context"
        );
        assert_eq!(heuristic_intent("   "), "other");
    }

    #[test]
    fn grammar_allows_every_intent() {
        let grammar = intent_grammar();
        assert!(grammar.starts_with("root ::= ("));
        for intent in INTENTS {
            assert!(grammar.contains(&format!("\"{intent}\"")), "{grammar}");
        }
    }

    #[test]
    fn only_exact_labels_parse() {
        assert_eq!(parse_intent("tool_use\n").as_deref(), Some("tool_use"));
        assert_eq!(parse_intent("tool_use please"), None);
        assert_eq!(parse_intent("TOOL_USE"), None);
        assert_eq!(parse_intent(""), None);
    }

    #[test]
    fn rules_win_over_the_default_and_missing_rules_fall_back() {
        let config = config();
        assert_eq!(
            choose_route(&config, "small_talk"),
            Some(("small", Some("phone-1")))
        );
        assert_eq!(choose_route(&config, "code"), Some(("large", None)));

        let empty = RoutingConfig::default();
        assert_eq!(choose_route(&empty, "small_talk"), None);
    }

    #[test]
    fn prompt_lists_the_taxonomy() {
        let prompt = classifier_prompt();
        for intent in INTENTS {
            assert!(prompt.contains(intent), "{prompt}");
        }
    }

    #[test]
    fn tool_selection_keeps_the_protocol_and_the_recent_turns() {
        let messages: Vec<ChatMessage> = (0..8)
            .map(|index| ChatMessage {
                role: if index == 0 { "system" } else { "user" }.to_owned(),
                content: format!("m{index}"),
            })
            .collect();
        let recent = recent_messages(&messages);
        assert_eq!(
            recent
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            vec!["m0", "m4", "m5", "m6", "m7"]
        );
    }
}
