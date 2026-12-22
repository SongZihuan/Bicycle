
use bicycle_protocol::openai::*;
use serde_json::Value;
use serde_json::json;

#[test]
fn parses_realistic_request_and_ignores_unknown_fields() {
    let raw = json!({
        "model": "qwen2.5-7b-instruct-q4_k_m",
        "messages": [
            { "role": "system", "content": "You are helpful." },
            { "role": "user", "content": [{ "type": "text", "text": "你好" }] }
        ],
        "stream": true,
        "stream_options": { "include_usage": true },
        "max_tokens": 256,
        "temperature": 0.2,
        "tools": [{ "type": "function", "function": { "name": "x" } }],
        "response_format": { "type": "json_object" },
        "unknown_future_field": 1
    });

    let req: ChatCompletionRequest = serde_json::from_value(raw).unwrap();
    assert_eq!(req.model, "qwen2.5-7b-instruct-q4_k_m");
    assert_eq!(req.messages.len(), 2);
    assert_eq!(req.messages[1].text(), "你好");
    assert!(req.is_streaming());
    assert_eq!(req.max_output_tokens(), Some(256));
    assert!(req.include_usage());
}

#[test]
fn max_completion_tokens_wins_over_max_tokens() {
    let req: ChatCompletionRequest = serde_json::from_value(json!({
        "model": "m",
        "messages": [],
        "max_tokens": 10,
        "max_completion_tokens": 20
    }))
    .unwrap();
    assert_eq!(req.max_output_tokens(), Some(20));
}

#[test]
fn stop_sequences() {
    let one: Stop = serde_json::from_value(json!("\n\n")).unwrap();
    assert!(one.matches("a\n\nb"));
    let many: Stop = serde_json::from_value(json!(["END", "STOP"])).unwrap();
    assert!(many.matches("xSTOPy"));
    assert!(!many.matches("plain"));
}

#[test]
fn response_serializes_like_openai() {
    let mut resp = ChatCompletionResponse::new("chatcmpl-1", "qwen", 1_700_000_000);
    resp.choices.push(ChatChoice {
        index: 0,
        message: AssistantMessage::text("你好！"),
        finish_reason: Some(FinishReason::Stop),
    });
    resp.usage = Some(Usage::new(10, 3));

    let v: Value = serde_json::to_value(&resp).unwrap();
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["choices"][0]["message"]["role"], "assistant");
    assert_eq!(v["choices"][0]["message"]["content"], "你好！");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["usage"]["total_tokens"], 13);
}

#[test]
fn content_chunk_shape() {
    let chunk = ChatCompletionChunk::content("c1", "qwen", 1, "你");
    let v: Value = serde_json::to_value(&chunk).unwrap();
    assert_eq!(v["object"], "chat.completion.chunk");
    assert_eq!(v["choices"][0]["delta"]["content"], "你");
    assert!(v["choices"][0]["finish_reason"].is_null());
    assert!(v.get("usage").is_none());
}

#[test]
fn finish_and_usage_chunks() {
    let finish = ChatCompletionChunk::finish("c1", "qwen", 1, FinishReason::Length);
    let v: Value = serde_json::to_value(&finish).unwrap();
    assert_eq!(v["choices"][0]["finish_reason"], "length");
    assert_eq!(v["choices"][0]["delta"], json!({}));

    let usage = ChatCompletionChunk::usage("c1", "qwen", 1, Usage::new(4, 2));
    let v: Value = serde_json::to_value(&usage).unwrap();
    assert_eq!(v["choices"], json!([]));
    assert_eq!(v["usage"]["total_tokens"], 6);
}

#[test]
fn include_usage_emits_null_usage_until_final_chunk() {
    let chunk = ChatCompletionChunk::content("c1", "qwen", 1, "hi").with_include_usage(true);
    let v: Value = serde_json::to_value(&chunk).unwrap();
    assert!(v.get("usage").is_some_and(Value::is_null));

    let finish =
        ChatCompletionChunk::finish("c1", "qwen", 1, FinishReason::Stop).with_include_usage(true);
    let v: Value = serde_json::to_value(&finish).unwrap();
    assert!(v.get("usage").is_some_and(Value::is_null));

    let usage = ChatCompletionChunk::usage("c1", "qwen", 1, Usage::new(4, 2));
    let v: Value = serde_json::to_value(&usage).unwrap();
    assert_eq!(v["usage"]["total_tokens"], 6);
}

#[test]
fn prompt_accepts_openapi_variants() {
    let tokens: Prompt = serde_json::from_value(json!([1, 2, 3])).unwrap();
    assert!(tokens.is_tokens());
    assert!(tokens.single().is_none());

    let batches: Prompt = serde_json::from_value(json!([[1, 2], [3]])).unwrap();
    assert!(batches.is_tokens());

    let single: Prompt = serde_json::from_value(json!(["only"])).unwrap();
    assert!(!single.is_tokens());
    assert_eq!(single.single(), Some("only"));
}

#[test]
fn embeddings_validate_empty_and_token_inputs() {
    let base = json!({ "model": "m" });
    let with_input = |input: Value| {
        let mut v = base.clone();
        v["input"] = input;
        serde_json::from_value::<EmbeddingsRequest>(v).unwrap()
    };
    assert!(with_input(json!("")).texts().is_none());
    assert!(with_input(json!(["a", ""])).texts().is_none());
    assert!(with_input(json!([])).texts().is_none());
    assert!(with_input(json!([12, 34])).texts().is_none());
    assert_eq!(with_input(json!(["a", "b"])).texts().unwrap(), ["a", "b"]);

    let mut req = with_input(json!("hello"));
    assert!(!req.wants_base64());
    req.encoding_format = Some(EncodingFormat::Base64);
    assert!(req.wants_base64());
}

#[test]
fn sse_done_marker() {
    assert_eq!(SSE_DONE, "[DONE]");
}

#[test]
fn model_list_shape() {
    let list = ModelList::new(vec![Model::new("qwen", "bicycle", 0)]);
    let v: Value = serde_json::to_value(&list).unwrap();
    assert_eq!(v["object"], "list");
    assert_eq!(v["data"][0]["object"], "model");
    assert_eq!(v["data"][0]["owned_by"], "bicycle");
}

#[test]
fn error_shape() {
    let err = ErrorResponse::new(
        "invalid_request_error",
        "bad model",
        Some("model"),
        Some("model_not_found"),
    );
    let v: Value = serde_json::to_value(&err).unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error");
    assert_eq!(v["error"]["param"], "model");
    assert_eq!(v["error"]["code"], "model_not_found");
}
