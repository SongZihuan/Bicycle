
use bicycle_protocol::anthropic::*;
use serde_json::Value;
use serde_json::json;

#[test]
fn parses_realistic_request_and_ignores_unknown_fields() {
    let raw = json!({
        "model": "qwen2.5-7b-instruct-q4_k_m",
        "system": [{ "type": "text", "text": "You are helpful." }],
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "你好" }] },
            {
                "role": "assistant",
                "content": [{ "type": "text", "text": "你好！" }]
            },
            {
                "role": "user",
                "content": [
                    { "type": "image", "source": { "data": "..." } },
                    { "type": "text", "text": "这张图里有什么？" }
                ]
            }
        ],
        "max_tokens": 256,
        "temperature": 0.2,
        "stop_sequences": ["END"],
        "stream": true,
        "metadata": { "user_id": "u1" },
        "tools": [{ "name": "x" }],
        "unknown_future_field": 1
    });

    let req: MessagesRequest = serde_json::from_value(raw).unwrap();
    assert_eq!(req.model, "qwen2.5-7b-instruct-q4_k_m");
    assert_eq!(req.system.as_ref().unwrap().text(), "You are helpful.");
    assert_eq!(req.messages.len(), 3);
    assert_eq!(req.messages[2].text(), "这张图里有什么？");
    assert!(req.is_streaming());
    assert_eq!(req.max_tokens, Some(256));
    assert_eq!(req.stop_sequences.as_deref().unwrap(), ["END"]);
    assert_eq!(req.affinity(), Some("u1"));
}

#[test]
fn affinity_prefers_session_extension() {
    let req: MessagesRequest = serde_json::from_value(json!({
        "model": "m",
        "messages": [],
        "session_id": "s1",
        "metadata": { "user_id": "u1" }
    }))
    .unwrap();
    assert_eq!(req.affinity(), Some("s1"));
}

#[test]
fn response_serializes_like_anthropic() {
    let mut response = MessagesResponse::new("msg_1", "qwen", Usage::new(10, 3));
    response.content.push(ResponseBlock::text("你好！"));
    response.stop_reason = Some(StopReason::EndTurn);

    let v: Value = serde_json::to_value(&response).unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["role"], "assistant");
    assert_eq!(v["content"][0]["type"], "text");
    assert_eq!(v["content"][0]["text"], "你好！");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!(v["usage"]["input_tokens"], 10);
    assert_eq!(v["usage"]["output_tokens"], 3);
    // The real API always carries `stop_sequence`, null when unset.
    assert!(v["stop_sequence"].is_null());
}

#[test]
fn stream_events_serialize_with_type_tags() {
    let start = StreamEvent::MessageStart {
        message: MessagesResponse::new("msg_1", "qwen", Usage::new(10, 1)),
    };
    let v: Value = serde_json::to_value(&start).unwrap();
    assert_eq!(v["type"], "message_start");
    assert_eq!(v["message"]["type"], "message");
    assert_eq!(start.event_name(), "message_start");

    let delta = StreamEvent::ContentBlockDelta {
        index: 0,
        delta: ContentBlockDelta::TextDelta { text: "你".into() },
    };
    let v: Value = serde_json::to_value(&delta).unwrap();
    assert_eq!(v["type"], "content_block_delta");
    assert_eq!(v["delta"]["type"], "text_delta");

    let done = StreamEvent::MessageDelta {
        delta: MessageDelta {
            stop_reason: Some(StopReason::MaxTokens),
            stop_sequence: None,
        },
        usage: OutputUsage::new(0, 5),
    };
    let v: Value = serde_json::to_value(&done).unwrap();
    assert_eq!(v["type"], "message_delta");
    assert_eq!(v["delta"]["stop_reason"], "max_tokens");
    assert_eq!(v["usage"]["output_tokens"], 5);

    let stop = StreamEvent::MessageStop;
    assert_eq!(
        serde_json::to_value(&stop).unwrap(),
        json!({ "type": "message_stop" })
    );
}

#[test]
fn error_shape() {
    let err = ErrorResponse::new("invalid_request_error", "bad model");
    let v: Value = serde_json::to_value(&err).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "invalid_request_error");
    assert_eq!(v["error"]["message"], "bad model");
}

#[test]
fn sse_done_marker() {
    assert_eq!(SSE_DONE, "[DONE]");
}
