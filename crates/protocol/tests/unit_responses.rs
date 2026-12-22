
use bicycle_protocol::responses::*;
use serde_json::Value;
use serde_json::json;

#[test]
fn parses_realistic_request_and_ignores_unknown_fields() {
    let raw = json!({
        "model": "qwen2.5-7b-instruct-q4_k_m",
        "instructions": "You are helpful.",
        "input": [
            { "role": "user", "content": "你好" },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "你好！" }]
            },
            {
                "role": "user",
                "content": [{ "type": "input_text", "text": "继续" }]
            }
        ],
        "max_output_tokens": 256,
        "temperature": 0.2,
        "stop": ["END"],
        "stream": true,
        "tools": [{ "type": "function" }],
        "unknown_future_field": 1
    });

    let req: ResponsesRequest = serde_json::from_value(raw).unwrap();
    assert_eq!(req.model, "qwen2.5-7b-instruct-q4_k_m");
    assert_eq!(req.instructions.as_deref(), Some("You are helpful."));
    let items = req.input.as_ref().unwrap().items();
    assert_eq!(items.len(), 3);
    assert_eq!(items[2].text(), "继续");
    assert!(req.is_streaming());
    assert_eq!(req.max_output_tokens, Some(256));
}

#[test]
fn response_serializes_like_openai() {
    let mut response = Response::new("resp_1", "qwen", 1_700_000_000);
    let mut message = OutputMessage::new("msg_1");
    message.status = "completed".into();
    message.content.push(OutputText::new("你好！"));
    response.output.push(message);
    response.status = ResponseStatus::Completed;
    response.usage = Some(ResponseUsage::new(10, 3));

    let v: Value = serde_json::to_value(&response).unwrap();
    assert_eq!(v["object"], "response");
    assert_eq!(v["status"], "completed");
    assert_eq!(v["output"][0]["type"], "message");
    assert_eq!(v["output"][0]["content"][0]["type"], "output_text");
    assert_eq!(v["output"][0]["content"][0]["text"], "你好！");
    assert_eq!(v["usage"]["total_tokens"], 13);
    assert_eq!(v["tool_choice"], "auto");
}

#[test]
fn stream_events_serialize_with_dotted_types() {
    let created = ResponseStreamEvent::ResponseCreated {
        response: Response::new("resp_1", "qwen", 1),
    };
    let v: Value = serde_json::to_value(&created).unwrap();
    assert_eq!(v["type"], "response.created");
    assert_eq!(created.event_name(), "response.created");

    let delta = ResponseStreamEvent::ResponseOutputTextDelta {
        item_id: "msg_1".into(),
        output_index: 0,
        content_index: 0,
        delta: "你".into(),
    };
    let v: Value = serde_json::to_value(&delta).unwrap();
    assert_eq!(v["type"], "response.output_text.delta");
    assert_eq!(v["delta"], "你");

    let completed = ResponseStreamEvent::ResponseCompleted {
        response: Response::new("resp_1", "qwen", 1),
    };
    assert_eq!(
        serde_json::to_value(&completed).unwrap()["type"],
        "response.completed"
    );
}
