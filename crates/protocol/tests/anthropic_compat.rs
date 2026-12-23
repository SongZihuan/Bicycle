//! Wire compatibility between `bicycle_protocol::anthropic` and the official
//! `anthropic` SDK (`Message`, `MessageStreamEvent`, `MessageCreateParams`).

use anthropic::types::messages::{
    ContentBlock, ContentBlockParam, Message, MessageCreateParams, MessageParam,
    MessageStreamEvent, StopReason,
};
use bicycle_protocol::anthropic::{
    affinity, error_event_value, error_response, event_content_block_stop, event_message_delta,
    event_message_start, event_message_stop, event_text_delta, event_text_start, message_text,
    new_message, sampling_overrides, system_text, text_block, usage,
};

fn sample_response() -> Message {
    new_message(
        "msg_1",
        "qwen",
        vec![text_block("你好！")],
        Some(StopReason::EndTurn),
        None,
        &usage(10, 3),
    )
}

#[test]
fn response_round_trips_through_sdk_message() {
    let json = serde_json::to_string(&sample_response()).unwrap();
    let parsed: Message = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.id, "msg_1");
    assert_eq!(parsed.model.as_str(), "qwen");
    assert_eq!(parsed.role(), "assistant");
    assert_eq!(
        parsed.stop_reason.as_ref().map(StopReason::as_str),
        Some("end_turn")
    );
    match &parsed.content[0] {
        ContentBlock::Text(text) => assert_eq!(text.text, "你好！"),
        other => panic!("expected text block, got {other:?}"),
    }
    assert_eq!(parsed.usage.input_tokens, 10);
    assert_eq!(parsed.usage.output_tokens, 3);
}

#[test]
fn stream_events_round_trip_as_sdk_events() {
    let events = vec![
        event_message_start(&sample_response()),
        event_text_start(0),
        event_text_delta(0, "你"),
        event_content_block_stop(0),
        event_message_delta(StopReason::EndTurn, None, 3),
        event_message_stop(),
    ];
    for event in events {
        let json = serde_json::to_string(&event).unwrap();
        let parsed: MessageStreamEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.kind(), event.kind());
        match (&event, &parsed) {
            (MessageStreamEvent::MessageDelta(a), MessageStreamEvent::MessageDelta(b)) => {
                assert_eq!(b.usage.as_ref().map(|u| u.output_tokens), Some(3));
                assert_eq!(
                    a.delta.stop_reason.as_ref().map(StopReason::as_str),
                    b.delta.stop_reason.as_ref().map(StopReason::as_str)
                );
            }
            (
                MessageStreamEvent::ContentBlockDelta(a),
                MessageStreamEvent::ContentBlockDelta(b),
            ) => {
                assert_eq!(a.index, b.index);
            }
            _ => {}
        }
    }
}

#[test]
fn error_shapes_match_anthropic_wire() {
    let err = error_response("invalid_request_error", "bad model");
    let value: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&err).unwrap()).unwrap();
    assert_eq!(value["type"], "error");
    assert_eq!(value["error"]["type"], "invalid_request_error");
    assert_eq!(value["error"]["message"], "bad model");

    let sse = error_event_value("api_error", "boom");
    let detail: anthropic::types::shared::ErrorObject =
        serde_json::from_value(sse["error"].clone()).unwrap();
    assert_eq!(detail.kind(), "api_error");
    assert_eq!(detail.message(), Some("boom"));
}

#[test]
fn sdk_built_request_deserializes_into_ours() {
    let params = MessageCreateParams::new(
        "qwen",
        vec![
            MessageParam::user("你好"),
            MessageParam::assistant("你好！"),
        ],
        256,
    )
    .system("You are helpful.")
    .stop_sequences(["END".to_owned()]);
    let mut json = serde_json::to_value(&params).unwrap();
    json["stream"] = serde_json::Value::Bool(true);
    json["temperature"] = serde_json::json!(0.2);
    json["metadata"] = serde_json::json!({"user_id": "s-9"});

    let parsed: MessageCreateParams = serde_json::from_value(json).unwrap();
    assert_eq!(parsed.model.as_str(), "qwen");
    assert_eq!(parsed.messages.len(), 2);
    assert_eq!(message_text(&parsed.messages[0]), "你好");
    assert_eq!(parsed.max_tokens, 256);
    assert_eq!(
        serde_json::to_value(&parsed).unwrap()["temperature"],
        serde_json::json!(0.2)
    );
    let overrides = sampling_overrides(&parsed).unwrap();
    assert_eq!(overrides.temperature, Some(0.2));
    assert_eq!(overrides.top_p, None);
    assert_eq!(overrides.top_k, None);
    assert_eq!(parsed.stop_sequences.as_deref().unwrap(), ["END"]);
    assert_eq!(
        system_text(parsed.system.as_ref().unwrap()),
        "You are helpful."
    );
    assert_eq!(affinity(&parsed), Some("s-9"));
}

#[test]
fn sampling_overrides_reject_non_numeric_values() {
    let parsed: MessageCreateParams = serde_json::from_value(serde_json::json!({
        "model": "qwen",
        "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}],
        "top_k": "many"
    }))
    .unwrap();
    assert!(sampling_overrides(&parsed).is_err());
}

#[test]
fn block_params_keep_images_and_tools() {
    let req: MessageCreateParams = serde_json::from_value(serde_json::json!({
        "model": "qwen",
        "max_tokens": 64,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                {"type": "text", "text": "看图"}
            ]
        }]
    }))
    .unwrap();
    assert_eq!(message_text(&req.messages[0]), "看图");
    assert!(matches!(
        req.messages[0].content(),
        Some(c) if matches!(&*c, anthropic::types::messages::MessageContentParam::Blocks(blocks)
            if blocks.len() == 2 && matches!(blocks[0], ContentBlockParam::Image(_)))
    ));
}
