//! Wire compatibility between `bicycle_protocol::openai` and `async-openai`.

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
    ChatCompletionRequest, FinishReason, base64_embeddings_response, chat_chunk,
    chat_completion_response, completion_choice, completion_chunk_text, completion_response,
    content_chunk, embedding_texts, finish_chunk, float_embeddings_response, model, model_list,
    usage, usage_chunk, wants_base64,
};

#[test]
fn response_parses_with_async_openai() {
    let mut resp = chat_completion_response("chatcmpl-1", "qwen", 1_700_000_000);
    resp.choices.push(bicycle_protocol::openai::ChatChoice {
        index: 0,
        message: bicycle_protocol::openai::assistant_message(Some("你好！".into()), None),
        finish_reason: Some(FinishReason::Stop),
        logprobs: None,
    });
    resp.usage = Some(usage(10, 3));

    let json = serde_json::to_string(&resp).unwrap();
    let parsed: CreateChatCompletionResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.id, "chatcmpl-1");
    assert_eq!(parsed.model, "qwen");
    assert_eq!(parsed.choices[0].index, 0);
    assert_eq!(parsed.choices[0].message.content.as_deref(), Some("你好！"));
    assert_eq!(parsed.usage.unwrap().total_tokens, 13);
}

#[test]
fn content_chunk_parses_with_async_openai() {
    let chunk = content_chunk("c1", "qwen", 1, "你");
    let json = serde_json::to_string(&chunk).unwrap();
    let parsed: CreateChatCompletionStreamResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.object, "chat.completion.chunk");
    assert_eq!(parsed.choices[0].delta.content.as_deref(), Some("你"));
    assert!(parsed.choices[0].finish_reason.is_none());
    assert!(parsed.usage.is_none());
}

#[test]
fn finish_chunk_parses_with_async_openai() {
    let chunk = finish_chunk("c1", "qwen", 1, FinishReason::Length);
    let json = serde_json::to_string(&chunk).unwrap();
    let parsed: CreateChatCompletionStreamResponse = serde_json::from_str(&json).unwrap();
    assert!(parsed.choices[0].finish_reason.is_some());
    assert!(parsed.choices[0].delta.content.is_none());
}

#[test]
fn usage_chunk_parses_with_async_openai() {
    let chunk = usage_chunk("c1", "qwen", 1, usage(4, 2));
    let json = serde_json::to_string(&chunk).unwrap();
    let parsed: CreateChatCompletionStreamResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.usage.unwrap().total_tokens, 6);
    assert!(parsed.choices.is_empty());
}

#[test]
fn stream_chunks_carry_null_usage_by_default() {
    let chunk = content_chunk("c1", "qwen", 1, "你");
    let value: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&chunk).unwrap()).unwrap();
    assert!(value.get("usage").is_some_and(serde_json::Value::is_null));

    let mut plain = chat_chunk("c1", "qwen", 1);
    plain.usage = None;
    assert_eq!(
        serde_json::to_value(plain).unwrap()["usage"],
        serde_json::Value::Null
    );
}

#[test]
fn model_list_parses_with_async_openai() {
    let list = model_list(vec![model("qwen", "bicycle", 0)]);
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
    assert_eq!(
        bicycle_protocol::openai::message_text(&req.messages[1]),
        "你好"
    );
    assert!(req.is_streaming());
    assert!(req.include_usage());
    assert_eq!(req.seed_value(), Some(-42));
    assert_eq!(req.max_output_tokens(), Some(128));
    assert_eq!(req.response_format.unwrap()["type"], "text");
    assert_eq!(req.tools.unwrap(), serde_json::json!([]));
    assert_eq!(req.tool_choice.unwrap(), serde_json::json!("none"));
}

#[test]
fn chat_request_preserves_bicycle_extensions_and_malformed_tools() {
    let req: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "session_id": "s1",
        "top_k": 40,
        "repeat_penalty": 1.1,
        "auto_execute_tools": true,
        "tools": {"not": "an array"},
        "stream": true
    }))
    .unwrap();
    assert_eq!(req.session_id.as_deref(), Some("s1"));
    assert_eq!(req.top_k, Some(40));
    assert_eq!(req.auto_execute_tools, Some(true));
    assert_eq!(
        req.tools.as_ref().unwrap()["not"],
        serde_json::Value::String("an array".into())
    );
    assert!(req.is_streaming());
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
    assert_eq!(
        bicycle_protocol::openai::prompt_single(&req.prompt),
        Some("Say hello")
    );

    let mut response = completion_response("cmpl_1", "qwen", 1_700_000_000);
    response.choices.push(completion_choice(
        "Hello!".into(),
        0,
        Some(FinishReason::Stop),
    ));
    response.usage = Some(usage(5, 2));
    let parsed: CreateCompletionResponse =
        serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
    assert_eq!(parsed.object, "text_completion");
    assert_eq!(parsed.choices[0].text, "Hello!");
    assert_eq!(parsed.usage.unwrap().total_tokens, 7);

    let chunk = completion_chunk_text("cmpl_1", "qwen", 1_700_000_000, "Hel");
    assert!(chunk.choices[0].finish_reason.is_none());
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
    let req: bicycle_protocol::openai::EmbeddingsRequest =
        serde_json::from_str(&serde_json::to_string(&sdk_req).unwrap()).unwrap();
    assert_eq!(embedding_texts(&req.input).unwrap(), ["hello", "world"]);
    assert!(!wants_base64(&req));

    let vectors = vec![vec![0.5, -1.25, 2.0]];
    let response = float_embeddings_response("qwen", vectors.clone(), 2);
    let parsed: CreateEmbeddingResponse =
        serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
    assert_eq!(parsed.data[0].embedding, vec![0.5, -1.25, 2.0]);

    let response = base64_embeddings_response("qwen", vectors, 2);
    let parsed: CreateBase64EmbeddingResponse =
        serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap();
    let decoded = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        &parsed.data[0].embedding.0,
    )
    .unwrap();
    let floats: Vec<f32> = decoded
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect();
    assert_eq!(floats, vec![0.5, -1.25, 2.0]);
}
