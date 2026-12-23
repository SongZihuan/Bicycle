//! Template rendering, tokenization endpoints and input token counting.

use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use bicycle_protocol::responses::CreateResponse;
use serde_json::{Value, json};

use crate::{
    api::server::{LlamaJson, estimate_text_tokens, invalid_request, not_supported},
    inference::tools,
    state::AppState,
};

/// Extract plain text from a string or OpenAI content-part array.
fn message_content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Value::String(text) => out.push_str(text),
                    Value::Object(map) => {
                        if let Some(text) = map.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        }
                    }
                    _ => {}
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// `POST /apply-template`: render a Jinja chat template into `{"prompt": ...}`.
///
/// Templates are resolved from `chat_template` in the request, then an inline
/// `chat_template` on the model manifest. GGUF-embedded templates stay on the
/// workers and are reported as unsupported when no inline template is given.
pub async fn apply_template(
    State(state): State<AppState>,
    LlamaJson(body): LlamaJson<Value>,
) -> Response {
    let Some(raw_messages) = body.get("messages").and_then(Value::as_array) else {
        return invalid_request("\"messages\" must be an array");
    };
    let mut messages = Vec::with_capacity(raw_messages.len());
    for raw in raw_messages {
        let Some(role) = raw.get("role").and_then(Value::as_str) else {
            return invalid_request("each message must have a string `role`");
        };
        let Some(content) = raw.get("content").and_then(message_content_text) else {
            return invalid_request(
                "each message must have a `content` string or text parts array",
            );
        };
        messages.push(json!({ "role": role, "content": content }));
    }

    let template = body
        .get("chat_template")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let model = body.get("model").and_then(Value::as_str)?;
            let manifest = state.repo.get(model)?;
            manifest
                .chat_template
                .filter(|t| t.contains("{{") || t.contains("{%"))
        });
    let Some(template) = template else {
        return not_supported(
            "No inline chat template is available at the router: pass `chat_template` in the request body or set an inline template on the model manifest.",
        );
    };

    let bos = body.get("bos_token").and_then(Value::as_str).unwrap_or("");
    let eos = body.get("eos_token").and_then(Value::as_str).unwrap_or("");
    let add_generation_prompt = body
        .get("add_generation_prompt")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let tools = body.get("tools").cloned().unwrap_or_else(|| json!([]));

    let messages_val = minijinja::Value::from(minijinja::value::Serde(&messages));
    let tools_val = minijinja::Value::from(minijinja::value::Serde(&tools));
    let mut env = minijinja::Environment::new();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Lenient);
    if let Err(err) = env.add_template_owned("chat".to_owned(), template) {
        return invalid_request(format!("template compile error: {err}"));
    }
    let Ok(tmpl) = env.get_template("chat") else {
        return invalid_request("template not found after compile");
    };
    match tmpl.render(minijinja::context! {
        messages => messages_val,
        bos_token => bos,
        eos_token => eos,
        add_generation_prompt => add_generation_prompt,
        tools => tools_val,
    }) {
        Ok(prompt) => Json(json!({ "prompt": prompt })).into_response(),
        Err(err) => invalid_request(format!("template render error: {err}")),
    }
}

/// `POST /tokenize`: vocabulary tokenizers live on workers; honest 501 for text.
pub async fn tokenize(LlamaJson(body): LlamaJson<Value>) -> Response {
    if body.get("content").is_none() {
        // Matches llama-server's `body.count("content") != 0` guard.
        return Json(json!({ "tokens": [] })).into_response();
    }
    not_supported(
        "Tokenization is not supported at the router: vocabulary tokenizers are not exposed over the worker protocol.",
    )
}

/// `POST /detokenize`: vocabulary detokenizers live on workers; honest 501.
pub async fn detokenize(LlamaJson(body): LlamaJson<Value>) -> Response {
    if body.get("tokens").is_none() {
        return Json(json!({ "content": "" })).into_response();
    }
    not_supported(
        "Detokenization is not supported at the router: vocabulary tokenizers are not exposed over the worker protocol.",
    )
}

fn estimate_chat_messages(messages: &Value, tools: Option<&Value>) -> u64 {
    let mut total = 3u64; // priming tokens
    if let Some(items) = messages.as_array() {
        for item in items {
            let text = item
                .get("content")
                .and_then(message_content_text)
                .unwrap_or_default();
            total = total.saturating_add(estimate_text_tokens(&text).saturating_add(4));
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                total = total.saturating_add(estimate_text_tokens(name));
            }
        }
    }
    if let Some(tools) = tools {
        total = total.saturating_add(estimate_text_tokens(&tools.to_string()));
    }
    total
}

/// `POST /chat/completions/input_tokens` and `/v1/chat/completions/input_tokens`.
pub async fn chat_input_tokens(LlamaJson(body): LlamaJson<Value>) -> Response {
    let Some(messages) = body.get("messages").filter(|m| m.is_array()) else {
        return invalid_request("\"messages\" must be provided as an array");
    };
    let input_tokens = estimate_chat_messages(messages, body.get("tools"));
    Json(json!({
        "object": "response.input_tokens",
        "input_tokens": input_tokens,
    }))
    .into_response()
}

/// `POST /responses/input_tokens` and `/v1/responses/input_tokens`. Models
/// routed to a native OpenAI upstream are forwarded to upstream
/// `/responses/input_tokens`; local/Anthropic models use the local estimate.
pub async fn responses_input_tokens(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    LlamaJson(body): LlamaJson<Value>,
) -> Response {
    if let Some(model) = body.get("model").and_then(Value::as_str)
        && let crate::inference::upstream::ModelTarget::Upstream(provider) =
            crate::inference::upstream::resolve_target(&state.config.upstreams, &state.repo, model)
        && provider.kind == crate::config::UpstreamKind::OpenAi
    {
        let mut forwarded = body.clone();
        forwarded["model"] = Value::String(provider.upstream_model(model));
        return crate::inference::upstream::responses_input_tokens(provider, forwarded).await;
    }
    let req: CreateResponse = match serde_json::from_value(body) {
        Ok(req) => req,
        Err(err) => return invalid_request(format!("invalid Responses request: {err}")),
    };
    let mut total = 3u64;
    if let Some(instructions) = &req.instructions {
        total = total.saturating_add(estimate_text_tokens(instructions));
    }
    match tools::responses_input_messages(&req.input) {
        Ok(messages) => {
            for message in &messages {
                total = total
                    .saturating_add(estimate_text_tokens(&message.content))
                    .saturating_add(4);
            }
        }
        Err(_) => {
            if let Ok(encoded) = serde_json::to_string(&req.input) {
                total = total.saturating_add(estimate_text_tokens(&encoded));
            }
        }
    }
    if let Some(tools) = &req.tools
        && let Ok(encoded) = serde_json::to_value(tools)
    {
        total = total.saturating_add(estimate_text_tokens(&encoded.to_string()));
    }
    Json(json!({
        "object": "response.input_tokens",
        "input_tokens": total,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_text_supports_parts() {
        assert_eq!(
            message_content_text(&json!([
                {"type": "text", "text": "a"},
                {"type": "text", "text": "b"}
            ])),
            Some("ab".to_owned())
        );
        assert_eq!(message_content_text(&json!("hi")), Some("hi".to_owned()));
    }

    #[test]
    fn chat_token_estimate_counts_messages() {
        let n = estimate_chat_messages(&json!([{"role": "user", "content": "hello world"}]), None);
        assert!(n >= 4);
    }
}
