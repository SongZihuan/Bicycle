//! Wire compatibility against the `async-anthropic` client crate.
//!
//! We hand-write the server types; these tests prove that the JSON we emit
//! deserializes cleanly with `async-anthropic`, and that requests built with
//! `async-anthropic` types deserialize into ours. The crate's
//! `MessagesStreamEvent` is a faithful per-event SSE model, so the streaming
//! direction is covered event by event.

use async_anthropic::{
    errors::StreamError,
    types::{
        ContentBlockDelta as SdkContentBlockDelta, CreateMessagesRequest, CreateMessagesResponse,
        MessageContent as SdkMessageContent, MessageDelta as SdkMessageDelta,
        MessageRole as SdkMessageRole, MessagesStreamEvent, Text as SdkText,
    },
};
use bicycle_protocol::anthropic::{
    ContentBlockDelta, ContentBlockStart, ErrorResponse, MessageDelta, MessagesRequest,
    MessagesResponse, OutputUsage, StreamEvent, TextBlock, Usage,
};

fn sample_response() -> MessagesResponse {
    let mut response = MessagesResponse::new("msg_1", "qwen", Usage::new(10, 3));
    response.content.push(TextBlock::new("你好！"));
    response.stop_reason = Some(bicycle_protocol::anthropic::StopReason::EndTurn);
    response
}

#[test]
fn response_parses_with_async_anthropic() {
    let json = serde_json::to_string(&sample_response()).unwrap();
    let parsed: CreateMessagesResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.id.as_deref(), Some("msg_1"));
    assert_eq!(parsed.model.as_deref(), Some("qwen"));
    assert_eq!(parsed.stop_reason.as_deref(), Some("end_turn"));
    let text = parsed.content.as_ref().unwrap()[0]
        .as_text()
        .expect("text block");
    assert_eq!(text.text, "你好！");
    let usage = parsed.usage.unwrap();
    assert_eq!(usage.input_tokens, Some(10));
    assert_eq!(usage.output_tokens, Some(3));
}

#[test]
fn message_start_parses_with_async_anthropic() {
    let event = StreamEvent::MessageStart {
        message: sample_response(),
    };
    let json = serde_json::to_string(&event).unwrap();
    let parsed: MessagesStreamEvent = serde_json::from_str(&json).unwrap();
    let MessagesStreamEvent::MessageStart { message, usage } = parsed else {
        panic!("expected message_start, got {parsed:?}");
    };
    assert_eq!(message.id, "msg_1");
    assert_eq!(message.role, "assistant");
    assert!(usage.is_none()); // Bicycle carries usage inside `message`
    assert_eq!(message.usage.unwrap().input_tokens, Some(10));
}

#[test]
fn content_block_start_parses_with_async_anthropic() {
    let event = StreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlockStart::text(),
    };
    let json = serde_json::to_string(&event).unwrap();
    let parsed: MessagesStreamEvent = serde_json::from_str(&json).unwrap();
    let MessagesStreamEvent::ContentBlockStart { index, content_block } = parsed else {
        panic!("expected content_block_start, got {parsed:?}");
    };
    assert_eq!(index, 0);
    assert_eq!(
        content_block,
        SdkMessageContent::Text(SdkText::from(""))
    );
}

#[test]
fn content_block_delta_parses_with_async_anthropic() {
    let event = StreamEvent::ContentBlockDelta {
        index: 0,
        delta: ContentBlockDelta::TextDelta { text: "你".into() },
    };
    let json = serde_json::to_string(&event).unwrap();
    let parsed: MessagesStreamEvent = serde_json::from_str(&json).unwrap();
    let MessagesStreamEvent::ContentBlockDelta { index, delta } = parsed else {
        panic!("expected content_block_delta, got {parsed:?}");
    };
    assert_eq!(index, 0);
    assert_eq!(
        delta,
        SdkContentBlockDelta::TextDelta { text: "你".into() }
    );
}

#[test]
fn content_block_stop_parses_with_async_anthropic() {
    let json = serde_json::to_string(&StreamEvent::ContentBlockStop { index: 0 }).unwrap();
    let parsed: MessagesStreamEvent = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, MessagesStreamEvent::ContentBlockStop { index: 0 });
}

#[test]
fn message_delta_parses_with_async_anthropic() {
    let event = StreamEvent::MessageDelta {
        delta: MessageDelta {
            stop_reason: Some(bicycle_protocol::anthropic::StopReason::EndTurn),
            stop_sequence: None,
        },
        usage: OutputUsage::new(10, 3),
    };
    let json = serde_json::to_string(&event).unwrap();
    let parsed: MessagesStreamEvent = serde_json::from_str(&json).unwrap();
    let MessagesStreamEvent::MessageDelta { delta, usage } = parsed else {
        panic!("expected message_delta, got {parsed:?}");
    };
    assert_eq!(
        delta,
        SdkMessageDelta {
            stop_reason: Some("end_turn".into()),
            stop_sequence: None,
        }
    );
    assert_eq!(usage.unwrap().output_tokens, Some(3));
}

#[test]
fn message_stop_parses_with_async_anthropic() {
    let json = serde_json::to_string(&StreamEvent::MessageStop).unwrap();
    let parsed: MessagesStreamEvent = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, MessagesStreamEvent::MessageStop);
}

#[test]
fn error_event_body_parses_with_async_anthropic() {
    // The SSE `error` event carries an ErrorDetail-shaped body; the SDK's
    // StreamError is its client-side counterpart.
    let detail = ErrorResponse::new("invalid_request_error", "bad model").error;
    let json = serde_json::to_string(&detail).unwrap();
    let parsed: StreamError = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.error_type, "invalid_request_error");
    assert_eq!(parsed.message, "bad model");
}

#[test]
fn sdk_request_deserializes_into_ours() {
    // A request in the exact shape async-anthropic clients emit.
    let request = CreateMessagesRequest {
        messages: vec![async_anthropic::types::Message {
            role: SdkMessageRole::User,
            content: "你好".into(),
        }],
        model: "qwen".into(),
        max_tokens: 256,
        metadata: None,
        stop_sequences: Some(vec!["END".into()]),
        stream: true,
        temperature: Some(0.2),
        tool_choice: None,
        tools: None,
        top_k: None,
        top_p: None,
        system: Some("You are helpful.".into()),
        thinking: None,
        service_tier: None,
    };
    let json = serde_json::to_string(&request).unwrap();
    let parsed: MessagesRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.model, "qwen");
    assert_eq!(parsed.messages.len(), 1);
    assert_eq!(parsed.messages[0].text(), "你好");
    assert_eq!(parsed.max_tokens, Some(256));
    assert_eq!(parsed.temperature, Some(0.2));
    assert_eq!(parsed.stop_sequences.as_deref().unwrap(), ["END"]);
    assert!(parsed.is_streaming());
    assert_eq!(parsed.system.as_ref().unwrap().text(), "You are helpful.");
}
