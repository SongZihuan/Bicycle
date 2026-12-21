//! Wire compatibility against a real OpenAI client crate (plan D).
//!
//! We hand-write the server types; these tests prove that the JSON we emit
//! deserializes cleanly with `async-openai` (generated from the official
//! OpenAI OpenAPI spec), and that `async-openai` client requests deserialize
//! into our request types.

use async_openai::types::chat::{
    ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestUserMessageArgs,
    ChatCompletionStreamOptions, ChatCompletionToolChoiceOption, CreateChatCompletionRequestArgs,
    CreateChatCompletionResponse, CreateChatCompletionStreamResponse, ResponseFormat,
    StopConfiguration, ToolChoiceOptions,
};
use async_openai::types::completions::{CreateCompletionRequestArgs, CreateCompletionResponse};
use async_openai::types::embeddings::{
    CreateBase64EmbeddingResponse, CreateEmbeddingRequestArgs, CreateEmbeddingResponse,
    EncodingFormat as SdkEncodingFormat,
};
use async_openai::types::models::ListModelResponse;
use bicycle_protocol::openai::{
    AssistantMessage, ChatChoice, ChatCompletionChunk, ChatCompletionRequest,
    ChatCompletionResponse, CompletionChoice, CompletionChunk, CompletionResponse,
    EmbeddingsRequest, EmbeddingsResponse, EmbeddingsUsage, FinishReason, Model, ModelList, Usage,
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
fn include_usage_intermediate_chunks_carry_null_usage() {
    let chunk = ChatCompletionChunk::content("c1", "qwen", 1, "你").with_include_usage(true);
    let json = serde_json::to_string(&chunk).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(value.get("usage").is_some_and(serde_json::Value::is_null));

    let parsed: CreateChatCompletionStreamResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.choices[0].delta.content.as_deref(), Some("你"));
    assert!(parsed.usage.is_none());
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

#[test]
fn async_openai_chat_request_parses_with_noop_defaults() {
    // Clients built with `async-openai` often send the OpenAPI defaults:
    // `response_format: text`, `tools: []`, `tool_choice: none` and negative seeds.
    let sdk_req = CreateChatCompletionRequestArgs::default()
        .model("qwen")
        .messages([
            ChatCompletionRequestSystemMessageArgs::default()
                .content("You are helpful.")
                .build()
                .unwrap()
                .into(),
            ChatCompletionRequestUserMessageArgs::default()
                .content("你好")
                .build()
                .unwrap()
                .into(),
        ])
        .stream(true)
        .stream_options(ChatCompletionStreamOptions {
            include_usage: Some(true),
            include_obfuscation: None,
        })
        .response_format(ResponseFormat::Text)
        .tools(Vec::new())
        .tool_choice(ChatCompletionToolChoiceOption::Mode(
            ToolChoiceOptions::None,
        ))
        .stop(StopConfiguration::StringArray(vec!["END".into()]))
        .seed(-42_i64)
        .max_completion_tokens(128_u32)
        .build()
        .unwrap();

    let json = serde_json::to_string(&sdk_req).unwrap();
    let req: ChatCompletionRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(req.model, "qwen");
    assert_eq!(req.messages.len(), 2);
    assert!(req.is_streaming());
    assert!(req.include_usage());
    assert_eq!(req.seed, Some(-42));
    assert_eq!(req.max_output_tokens(), Some(128));
    assert_eq!(req.response_format.unwrap()["type"], "text");
    assert_eq!(req.tools.unwrap(), serde_json::json!([]));
    assert_eq!(req.tool_choice.unwrap(), serde_json::json!("none"));
}

#[test]
fn legacy_completions_round_trip_with_async_openai() {
    let sdk_req = CreateCompletionRequestArgs::default()
        .model("qwen")
        .prompt("Say hello")
        .stream_options(ChatCompletionStreamOptions {
            include_usage: Some(true),
            include_obfuscation: None,
        })
        .build()
        .unwrap();
    let req: bicycle_protocol::openai::CompletionsRequest =
        serde_json::from_str(&serde_json::to_string(&sdk_req).unwrap()).unwrap();
    assert!(req.include_usage());

    let mut response = CompletionResponse::new("cmpl_1", "qwen", 1_700_000_000);
    response.choices.push(CompletionChoice {
        text: "Hello!".into(),
        index: 0,
        finish_reason: Some(FinishReason::Stop),
        logprobs: None,
    });
    response.usage = Some(Usage::new(5, 2));
    let parsed: CreateCompletionResponse =
        serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
    assert_eq!(parsed.object, "text_completion");
    assert_eq!(parsed.choices[0].text, "Hello!");
    assert_eq!(parsed.usage.unwrap().total_tokens, 7);

    let chunk =
        CompletionChunk::text("cmpl_1", "qwen", 1_700_000_000, "Hel").with_include_usage(true);
    let value: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&chunk).unwrap()).unwrap();
    assert!(value.get("usage").is_some_and(serde_json::Value::is_null));
}

#[test]
fn embeddings_round_trip_with_async_openai() {
    let sdk_req = CreateEmbeddingRequestArgs::default()
        .model("qwen")
        .input(["hello", "world"])
        .encoding_format(SdkEncodingFormat::Float)
        .dimensions(8_u32)
        .build()
        .unwrap();
    let req: EmbeddingsRequest =
        serde_json::from_str(&serde_json::to_string(&sdk_req).unwrap()).unwrap();
    assert_eq!(req.texts().unwrap(), ["hello", "world"]);
    assert!(!req.wants_base64());

    let mut response = EmbeddingsResponse {
        object: "list".into(),
        data: vec![bicycle_protocol::openai::EmbeddingObject {
            object: "embedding".into(),
            index: 0,
            embedding: bicycle_protocol::openai::EmbeddingValue::from_vector(
                vec![0.5, -1.25, 2.0],
                false,
            ),
        }],
        model: "qwen".into(),
        usage: EmbeddingsUsage {
            prompt_tokens: 2,
            total_tokens: 2,
        },
    };
    let parsed: CreateEmbeddingResponse =
        serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
    assert_eq!(parsed.data[0].embedding, vec![0.5, -1.25, 2.0]);

    response.data[0].embedding =
        bicycle_protocol::openai::EmbeddingValue::from_vector(vec![0.5, -1.25, 2.0], true);
    let parsed: CreateBase64EmbeddingResponse =
        serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
    let decoded = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        &parsed.data[0].embedding.0,
    )
    .unwrap();
    let floats: Vec<f32> = decoded
        .chunks_exact(4)
        .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
        .collect();
    assert_eq!(floats, vec![0.5, -1.25, 2.0]);
}
