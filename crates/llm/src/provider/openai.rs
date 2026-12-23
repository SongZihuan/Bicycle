//! OpenAI-compatible `/v1/chat/completions` adapter built on `async-openai`.
//!
//! `async-openai` owns the OpenAI request/response types and HTTP client; this
//! module only maps Bicycle's small provider surface onto them and normalizes
//! native tool calls into the agent's JSON envelope.

use std::collections::BTreeMap;

use async_openai::{
    Client,
    config::OpenAIConfig,
    error::OpenAIError,
    types::chat::{
        ChatCompletionMessageToolCalls, ChatCompletionRequestAssistantMessage,
        ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestUserMessage, CreateChatCompletionRequest,
        CreateChatCompletionRequestArgs, CreateChatCompletionResponse,
        CreateChatCompletionStreamResponse, FinishReason as OpenAiFinish, StopConfiguration,
    },
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

use super::{
    Completion, CompletionRequest, CompletionStream, FinishReason, ProviderConfig, ProviderError,
    Role, StreamEvent, Usage,
};

/// Concrete async-openai client used by [`super::HttpProvider`].
pub(super) type OpenAiClient = Client<OpenAIConfig>;

/// Build the client around the workspace's reqwest client (timeout, ring TLS).
pub(super) fn client(config: &ProviderConfig, http: reqwest::Client) -> OpenAiClient {
    let openai = OpenAIConfig::new()
        .with_api_base(config.api_root())
        .with_api_key(config.api_key.trim());
    Client::with_config(openai).with_http_client(http)
}

pub(super) async fn complete(
    client: &OpenAiClient,
    request: CompletionRequest,
) -> Result<Completion, ProviderError> {
    let request = build_request(&request, false)?;
    let response = client.chat().create(request).await.map_err(map_error)?;
    parse_response(response)
}

pub(super) async fn stream(
    client: &OpenAiClient,
    request: CompletionRequest,
) -> Result<CompletionStream, ProviderError> {
    let request = build_request(&request, true)?;
    let stream = client
        .chat()
        .create_stream(request)
        .await
        .map_err(map_error)?;
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        let mut stream = stream;
        let mut usage = Usage::default();
        let mut finish = FinishReason::Stop;
        let mut tools: BTreeMap<u32, (String, String)> = BTreeMap::new();
        while let Some(item) = stream.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(err) => {
                    let _ = tx.send(Err(map_error(err))).await;
                    return;
                }
            };
            consume_chunk(chunk, &tx, &mut usage, &mut finish, &mut tools).await;
            if tx.is_closed() {
                return;
            }
        }
        if let Some((name, arguments)) = tools.into_values().next() {
            let arguments: Value = serde_json::from_str(&arguments).unwrap_or_else(|_| json!({}));
            let envelope = json!({
                "action": "tool",
                "name": name,
                "arguments": arguments,
            })
            .to_string();
            let _ = tx.send(Ok(StreamEvent::Text(envelope))).await;
        }
        let _ = tx.send(Ok(StreamEvent::Finished { usage, finish })).await;
    });
    Ok(CompletionStream::from_receiver(rx))
}

async fn consume_chunk(
    chunk: CreateChatCompletionStreamResponse,
    tx: &mpsc::Sender<Result<StreamEvent, ProviderError>>,
    usage: &mut Usage,
    finish: &mut FinishReason,
    tools: &mut BTreeMap<u32, (String, String)>,
) {
    if let Some(reported) = chunk.usage {
        *usage = Usage::new(reported.prompt_tokens, reported.completion_tokens);
    }
    for choice in chunk.choices {
        if let Some(text) = choice.delta.content
            && !text.is_empty()
            && tx.send(Ok(StreamEvent::Text(text))).await.is_err()
        {
            return;
        }
        if let Some(reason) = choice.finish_reason {
            *finish = map_finish(reason);
        }
        if let Some(calls) = choice.delta.tool_calls {
            for call in calls {
                let Some(function) = call.function else {
                    continue;
                };
                let entry = tools.entry(call.index).or_default();
                if let Some(name) = function.name {
                    entry.0.push_str(&name);
                }
                if let Some(arguments) = function.arguments {
                    entry.1.push_str(&arguments);
                }
            }
        }
    }
}

fn build_request(
    request: &CompletionRequest,
    stream: bool,
) -> Result<CreateChatCompletionRequest, ProviderError> {
    let messages: Vec<ChatCompletionRequestMessage> =
        request.messages.iter().map(to_message).collect();
    let mut builder = CreateChatCompletionRequestArgs::default();
    builder
        .model(request.model.clone())
        .messages(messages)
        .max_tokens(request.max_tokens)
        .temperature(request.temperature);
    if !request.stop.is_empty() {
        builder.stop(StopConfiguration::StringArray(request.stop.clone()));
    }
    if stream {
        builder.stream(true);
    }
    builder
        .build()
        .map_err(|err| ProviderError::InvalidResponse(err.to_string()))
}

fn to_message(message: &super::Message) -> ChatCompletionRequestMessage {
    match message.role {
        Role::System => ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage::from(message.content.clone()),
        ),
        Role::User => ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage::from(
            message.content.clone(),
        )),
        Role::Assistant => ChatCompletionRequestMessage::Assistant(
            ChatCompletionRequestAssistantMessage::from(message.content.clone()),
        ),
    }
}

fn parse_response(response: CreateChatCompletionResponse) -> Result<Completion, ProviderError> {
    let choice = response
        .choices
        .first()
        .ok_or_else(|| ProviderError::InvalidResponse("missing choices[0]".to_owned()))?;
    let mut text = choice.message.content.clone().unwrap_or_default();
    if text.is_empty()
        && let Some(call) = choice
            .message
            .tool_calls
            .as_ref()
            .and_then(|calls| calls.first())
    {
        text = tool_call_envelope(call);
    }
    if text.is_empty() {
        return Err(ProviderError::EmptyReply);
    }
    let usage = response
        .usage
        .map(|usage| Usage::new(usage.prompt_tokens, usage.completion_tokens))
        .unwrap_or_default();
    let finish = choice
        .finish_reason
        .map(map_finish)
        .unwrap_or(FinishReason::Stop);
    Ok(Completion {
        text,
        usage,
        finish,
    })
}

fn tool_call_envelope(call: &ChatCompletionMessageToolCalls) -> String {
    let ChatCompletionMessageToolCalls::Function(call) = call else {
        return String::new();
    };
    let arguments: Value =
        serde_json::from_str(&call.function.arguments).unwrap_or_else(|_| json!({}));
    json!({
        "action": "tool",
        "name": call.function.name,
        "arguments": arguments,
    })
    .to_string()
}

fn map_finish(reason: OpenAiFinish) -> FinishReason {
    match reason {
        OpenAiFinish::Stop => FinishReason::Stop,
        OpenAiFinish::Length => FinishReason::Length,
        OpenAiFinish::ToolCalls | OpenAiFinish::FunctionCall => FinishReason::ToolCalls,
        OpenAiFinish::ContentFilter => FinishReason::Other("content_filter".to_owned()),
    }
}

fn map_error(err: OpenAIError) -> ProviderError {
    match err {
        OpenAIError::Reqwest(err) => ProviderError::Http(err),
        OpenAIError::ApiError(err) => ProviderError::Api {
            status: err.status_code.as_u16(),
            message: err.api_error.to_string(),
        },
        OpenAIError::JSONDeserialize(err, content) => {
            ProviderError::InvalidResponse(format!("{err}: {content}"))
        }
        OpenAIError::StreamError(err) => ProviderError::Stream(err.to_string()),
        OpenAIError::InvalidArgument(message) => ProviderError::InvalidResponse(message),
        other => ProviderError::InvalidResponse(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ChatProvider, HttpProvider, Message, ProviderKind, mock};

    #[tokio::test]
    async fn posts_an_openai_request_and_parses_the_reply() {
        let (base, captured) = mock::spawn(
            200,
            r#"{
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "m",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "你好" },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5 }
            }"#,
        )
        .await;
        let config = ProviderConfig::new(ProviderKind::OpenAi, format!("{base}/v1"), "m")
            .with_api_key("sk-test");
        let provider = HttpProvider::new(config).unwrap();
        let completion = provider
            .complete(CompletionRequest::new("m", vec![Message::user("hi")]))
            .await
            .unwrap();
        assert_eq!(completion.text, "你好");
        assert_eq!(completion.usage, Usage::new(3, 2));
        assert_eq!(completion.finish, FinishReason::Stop);

        let request = captured.await.unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.header("authorization"), Some("Bearer sk-test"));
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["model"], "m");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hi");
    }

    #[tokio::test]
    async fn streams_openai_sse_deltas_and_usage() {
        let (base, _) = mock::spawn_sse(
            200,
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你\"},\"finish_reason\":null}]}\n\n\
             data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"好\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        let config = ProviderConfig::new(ProviderKind::OpenAi, base, "m");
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
        assert_eq!(finished, Some((Usage::new(3, 2), FinishReason::Stop)));
    }

    #[tokio::test]
    async fn openai_api_errors_keep_status_and_body() {
        let (base, _) = mock::spawn(400, r#"{"error":{"message":"slow down"}}"#).await;
        let config = ProviderConfig::new(ProviderKind::OpenAi, base, "m");
        let provider = HttpProvider::new(config).unwrap();
        let err = provider
            .complete(CompletionRequest::new("m", vec![Message::user("hi")]))
            .await
            .unwrap_err();
        match err {
            ProviderError::Api { status, message } => {
                assert_eq!(status, 400);
                assert!(message.contains("slow down"), "{message}");
            }
            other => panic!("expected an API error, got {other:?}"),
        }
    }
}
