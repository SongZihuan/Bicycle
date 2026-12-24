//! Anthropic-compatible `/v1/messages` adapter built on the official
//! `anthropic` SDK.
//!
//! The SDK owns request/response types, HTTP and SSE parsing. This module maps
//! Bicycle's small provider surface onto it and folds native `tool_use` blocks
//! into the agent's JSON envelope.

use std::collections::BTreeMap;

use anthropic::{
    Client,
    types::messages::{
        ContentBlock, ContentBlockDelta, ContentBlockStartEventContentBlock, Message,
        MessageCreateParams, MessageParam, MessageStreamEvent, StopReason,
    },
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

use super::{
    Completion, CompletionRequest, CompletionStream, FinishReason, ProviderConfig, ProviderError,
    Role, StreamEvent, Usage,
};

/// Concrete official-SDK client used by [`super::HttpProvider`].
pub(super) type AnthropicClient = Client;

/// Build the official SDK client for one endpoint.
pub(super) fn client(config: &ProviderConfig) -> Result<Client, ProviderError> {
    let api_key = if config.api_key.trim().is_empty() {
        // The SDK requires some credential to send a request. The router's
        // open mode ignores it; a configured key is passed verbatim.
        "local"
    } else {
        config.api_key.trim()
    };
    // The SDK appends `/v1/messages` itself; our api_root already ends in /v1.
    let api_root = config.api_root();
    let base = api_root.strip_suffix("/v1").unwrap_or(&api_root);
    Client::builder()
        .base_url(base)
        .api_key(api_key)
        .timeout(config.timeout)
        .build()
        .map_err(|err| ProviderError::InvalidResponse(err.to_string()))
}

pub(super) async fn complete(
    client: &Client,
    request: CompletionRequest,
) -> Result<Completion, ProviderError> {
    let message = client
        .messages()
        .create(to_params(&request))
        .await
        .map_err(map_error)?;
    parse_message(&message)
}

pub(super) async fn stream(
    client: &Client,
    request: CompletionRequest,
) -> Result<CompletionStream, ProviderError> {
    let mut stream = client
        .messages()
        .create_stream(to_params(&request))
        .await
        .map_err(map_error)?;
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        let mut usage = Usage::default();
        let mut finish = FinishReason::Stop;
        // Streamed native tool calls, keyed by content-block index.
        let mut tools: BTreeMap<i64, (String, String)> = BTreeMap::new();
        while let Some(item) = stream.next().await {
            let event = match item {
                Ok(event) => event,
                Err(err) => {
                    let _ = tx.send(Err(map_error(err))).await;
                    return;
                }
            };
            match event {
                MessageStreamEvent::MessageStart(start) => {
                    usage.prompt_tokens = start.message.usage.input_tokens.max(0) as u32;
                }
                MessageStreamEvent::ContentBlockStart(start) => {
                    if let ContentBlockStartEventContentBlock::ToolUse(tool) = start.content_block {
                        tools.insert(start.index, (tool.name, String::new()));
                    }
                }
                MessageStreamEvent::ContentBlockDelta(delta) => match delta.delta {
                    ContentBlockDelta::Text(text) => {
                        if !text.text.is_empty()
                            && tx.send(Ok(StreamEvent::Text(text.text))).await.is_err()
                        {
                            return;
                        }
                    }
                    ContentBlockDelta::InputJson(partial) => {
                        if let Some((_, arguments)) = tools.get_mut(&delta.index) {
                            arguments.push_str(&partial.partial_json);
                        }
                    }
                    _ => {}
                },
                MessageStreamEvent::ContentBlockStop(stop) => {
                    if let Some((name, arguments)) = tools.remove(&stop.index) {
                        let arguments: Value =
                            serde_json::from_str(&arguments).unwrap_or_else(|_| json!({}));
                        if tx
                            .send(Ok(StreamEvent::Text(tool_envelope(&name, &arguments))))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                MessageStreamEvent::MessageDelta(delta) => {
                    if let Some(reported) = delta.usage {
                        usage.completion_tokens = reported.output_tokens.max(0) as u32;
                    }
                    if let Some(reason) = delta.delta.stop_reason {
                        finish = map_stop(&reason);
                    }
                }
                _ => {}
            }
        }
        let _ = tx.send(Ok(StreamEvent::Finished { usage, finish })).await;
    });
    Ok(CompletionStream::from_receiver(rx))
}

fn to_params(request: &CompletionRequest) -> MessageCreateParams {
    let mut system = Vec::new();
    let mut messages = Vec::new();
    let mut first_role = None;
    for message in &request.messages {
        match message.role {
            Role::System => system.push(message.content.clone()),
            Role::User => {
                first_role.get_or_insert(Role::User);
                messages.push(MessageParam::user(message.content.clone()));
            }
            Role::Assistant => {
                first_role.get_or_insert(Role::Assistant);
                messages.push(MessageParam::assistant(message.content.clone()));
            }
        }
    }
    if first_role == Some(Role::Assistant) {
        messages.insert(0, MessageParam::user("（继续）"));
    }
    let mut params =
        MessageCreateParams::new(request.model.clone(), messages, request.max_tokens as i64);
    if !system.is_empty() {
        params = params.system(system.join("\n\n"));
    }
    if !request.stop.is_empty() {
        params = params.stop_sequences(request.stop.clone());
    }
    params
}

fn parse_message(message: &Message) -> Result<Completion, ProviderError> {
    let mut text = String::new();
    let mut tool = None;
    for block in &message.content {
        match block {
            ContentBlock::Text(block) => text.push_str(&block.text),
            ContentBlock::ToolUse(block) if tool.is_none() => {
                tool = Some((block.name.clone(), block.input.clone()));
            }
            _ => {}
        }
    }
    if text.is_empty()
        && let Some((name, arguments)) = tool
    {
        text = tool_envelope(&name, &arguments);
    }
    if text.is_empty() {
        return Err(ProviderError::EmptyReply);
    }
    Ok(Completion {
        text,
        usage: Usage::new(
            message.usage.input_tokens.max(0) as u32,
            message.usage.output_tokens.max(0) as u32,
        ),
        finish: message
            .stop_reason
            .as_ref()
            .map(map_stop)
            .unwrap_or(FinishReason::Stop),
    })
}

fn tool_envelope(name: &str, arguments: &Value) -> String {
    json!({
        "action": "tool",
        "name": name,
        "arguments": arguments,
    })
    .to_string()
}

fn map_stop(reason: &StopReason) -> FinishReason {
    match reason {
        StopReason::EndTurn | StopReason::StopSequence | StopReason::PauseTurn => {
            FinishReason::Stop
        }
        StopReason::MaxTokens | StopReason::ModelContextWindowExceeded => FinishReason::Length,
        StopReason::ToolUse => FinishReason::ToolCalls,
        other => FinishReason::Other(other.as_str().to_owned()),
    }
}

fn map_error(err: impl Into<anthropic::Error>) -> ProviderError {
    let err = err.into();
    match err {
        anthropic::Error::Api(api) => ProviderError::Api {
            status: api.status().as_u16(),
            message: api.to_string(),
        },
        anthropic::Error::Event(event) => ProviderError::Stream(event.to_string()),
        anthropic::Error::Timeout(timeout) => ProviderError::Stream(timeout.to_string()),
        anthropic::Error::Connection(connection) => ProviderError::Stream(connection.to_string()),
        other => ProviderError::InvalidResponse(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ChatProvider, HttpProvider, Message, ProviderKind, mock};

    const MESSAGE: &str = r#"{
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-test",
        "content": [{ "type": "text", "text": "你好", "citations": null }],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {
            "input_tokens": 5,
            "output_tokens": 2,
            "cache_creation_input_tokens": null,
            "cache_read_input_tokens": null,
            "inference_geo": null,
            "service_tier": null
        },
        "container": null,
        "diagnostics": null,
        "stop_details": null
    }"#;

    #[tokio::test]
    async fn posts_an_anthropic_request_and_parses_text_blocks() {
        let (base, captured) = mock::spawn(200, MESSAGE).await;
        let config = ProviderConfig::new(ProviderKind::Anthropic, base, "claude-test")
            .with_api_key("ak-test");
        let provider = HttpProvider::new(config).unwrap();
        let completion = provider
            .complete(CompletionRequest::new(
                "claude-test",
                vec![
                    Message::system("rules"),
                    Message::user("hi"),
                    Message::assistant("ok"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(completion.text, "你好");
        assert_eq!(completion.usage, Usage::new(5, 2));
        assert_eq!(completion.finish, FinishReason::Stop);

        let request = captured.await.unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/messages");
        assert_eq!(request.header("authorization"), Some("Bearer ak-test"));
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["system"], "rules");
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][1]["role"], "assistant");
    }

    #[tokio::test]
    async fn streams_anthropic_text_and_usage() {
        let body = "event: message_start\n\
            data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"m\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0,\"cache_creation_input_tokens\":null,\"cache_read_input_tokens\":null,\"inference_geo\":null,\"service_tier\":null},\"container\":null,\"diagnostics\":null,\"stop_details\":null}}\n\n\
            event: content_block_start\n\
            data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\",\"citations\":null}}\n\n\
            event: content_block_delta\n\
            data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"你\"}}\n\n\
            event: content_block_delta\n\
            data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"好\"}}\n\n\
            event: content_block_stop\n\
            data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
            event: message_delta\n\
            data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"container\":null,\"stop_details\":null},\"usage\":{\"cache_creation_input_tokens\":null,\"cache_read_input_tokens\":null,\"input_tokens\":null,\"output_tokens\":2,\"output_tokens_details\":null,\"server_tool_use\":null}}\n\n\
            event: message_stop\n\
            data: {\"type\":\"message_stop\"}\n\n";
        let (base, _) = mock::spawn_sse(200, body).await;
        let config = ProviderConfig::new(ProviderKind::Anthropic, base, "m");
        let provider = HttpProvider::new(config).unwrap();
        let mut stream = provider
            .complete_stream(CompletionRequest::new("m", vec![Message::user("hi")]))
            .await
            .unwrap();
        let mut text = String::new();
        let mut finished = None;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                StreamEvent::Text(delta) => text.push_str(&delta),
                StreamEvent::Finished { usage, finish } => finished = Some((usage, finish)),
            }
        }
        assert_eq!(text, "你好");
        assert_eq!(finished, Some((Usage::new(5, 2), FinishReason::Stop)));
    }

    #[tokio::test]
    async fn native_tool_use_blocks_become_the_agent_envelope() {
        let response = r#"{
            "id": "msg_2",
            "type": "message",
            "role": "assistant",
            "model": "m",
            "content": [{
                "type": "tool_use",
                "id": "toolu_1",
                "name": "read_file",
                "input": { "path": "notes.txt" },
                "caller": { "type": "direct" },
                "toolset_name": null
            }],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 1,
                "output_tokens": 1,
                "cache_creation_input_tokens": null,
                "cache_read_input_tokens": null,
                "inference_geo": null,
                "service_tier": null
            },
            "container": null,
            "diagnostics": null,
            "stop_details": null
        }"#;
        let (base, _) = mock::spawn(200, response).await;
        let config = ProviderConfig::new(ProviderKind::Anthropic, base, "m");
        let provider = HttpProvider::new(config).unwrap();
        let completion = provider
            .complete(CompletionRequest::new("m", vec![Message::user("read it")]))
            .await
            .unwrap();
        assert_eq!(
            crate::agent::tools::parse_envelope(&completion.text).unwrap(),
            crate::agent::tools::Envelope::ToolCall {
                name: "read_file".into(),
                arguments: json!({ "path": "notes.txt" }),
            }
        );
        assert_eq!(completion.finish, FinishReason::ToolCalls);
    }

    #[tokio::test]
    async fn anthropic_api_errors_keep_status() {
        let (base, _) = mock::spawn(
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad input"}}"#,
        )
        .await;
        let config = ProviderConfig::new(ProviderKind::Anthropic, base, "m");
        let provider = HttpProvider::new(config).unwrap();
        let err = provider
            .complete(CompletionRequest::new("m", vec![Message::user("hi")]))
            .await
            .unwrap_err();
        match err {
            ProviderError::Api { status, message } => {
                assert_eq!(status, 400);
                assert!(message.contains("bad input"), "{message}");
            }
            other => panic!("expected an API error, got {other:?}"),
        }
    }
}
