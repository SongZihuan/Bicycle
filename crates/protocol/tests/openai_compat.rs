//! Wire compatibility against a real OpenAI client crate (plan D).
//!
//! We hand-write the server types; these tests prove that the JSON we emit
//! deserializes cleanly with `async-openai`, which is what actual clients use.

use async_openai::types::chat::{CreateChatCompletionResponse, CreateChatCompletionStreamResponse};
use async_openai::types::models::ListModelResponse;
use bicycle_protocol::openai::{
    AssistantMessage, ChatChoice, ChatCompletionChunk, ChatCompletionResponse, FinishReason,
    Model, ModelList, Usage,
};

#[test]
fn response_parses_with_async_openai() {
    let mut resp = ChatCompletionResponse::new("chatcmpl-1", "qwen", 1_700_000_000);
    resp.choices.push(ChatChoice {
        index: 0,
        message: AssistantMessage::text("你好！"),
        finish_reason: Some(FinishReason::Stop),
    });
    resp.usage = Some(Usage::new(10, 3));

    let json = serde_json::to_string(&resp).unwrap();
    let parsed: CreateChatCompletionResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.id, "chatcmpl-1");
    assert_eq!(parsed.model, "qwen");
    assert_eq!(parsed.choices[0].index, 0);
    assert_eq!(parsed.choices[0].message.content.as_deref(), Some("你好！"));
    assert!(parsed.usage.is_some());
}

#[test]
fn content_chunk_parses_with_async_openai() {
    let chunk = ChatCompletionChunk::content("c1", "qwen", 1, "你");
    let json = serde_json::to_string(&chunk).unwrap();
    let parsed: CreateChatCompletionStreamResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.object, "chat.completion.chunk");
    assert_eq!(parsed.choices[0].delta.content.as_deref(), Some("你"));
    assert!(parsed.choices[0].finish_reason.is_none());
    assert!(parsed.usage.is_none());
}

#[test]
fn finish_chunk_parses_with_async_openai() {
    let chunk = ChatCompletionChunk::finish("c1", "qwen", 1, FinishReason::Length);
    let json = serde_json::to_string(&chunk).unwrap();
    let parsed: CreateChatCompletionStreamResponse = serde_json::from_str(&json).unwrap();
    assert!(parsed.choices[0].finish_reason.is_some());
    assert!(parsed.choices[0].delta.content.is_none());
}

#[test]
fn usage_chunk_parses_with_async_openai() {
    let chunk = ChatCompletionChunk::usage("c1", "qwen", 1, Usage::new(4, 2));
    let json = serde_json::to_string(&chunk).unwrap();
    let parsed: CreateChatCompletionStreamResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.usage.unwrap().total_tokens, 6);
    assert!(parsed.choices.is_empty());
}

#[test]
fn model_list_parses_with_async_openai() {
    let list = ModelList::new(vec![Model::new("qwen", "bicycle", 0)]);
    let json = serde_json::to_string(&list).unwrap();
    let parsed: ListModelResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.object, "list");
    assert_eq!(parsed.data[0].id, "qwen");
    assert_eq!(parsed.data[0].owned_by, "bicycle");
}
