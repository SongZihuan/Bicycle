//! Unit tests extracted from `src/` module `api::v1::conversations`.
//! Source module: `api::v1::conversations`

use bicycle_protocol::openai::ItemContentInput;
use bicycle_router::api::v1::conversations::parse_item_id;
use bicycle_router::api::v1::conversations::with_title;
use bicycle_router::api::v1::conversations::*;
use serde_json::{Value, json};

#[test]
fn item_ids_roundtrip() {
    assert_eq!(item_id(42), "msg_42");
    assert_eq!(parse_item_id("msg_42").unwrap(), Some(42));
    assert_eq!(parse_item_id("42").unwrap(), Some(42));
    assert!(parse_item_id("nope").is_err());
}

#[test]
fn title_is_merged_into_metadata() {
    let merged = with_title(json!({ "origin": "cli" }), "Hello");
    assert_eq!(merged["title"], "Hello");
    assert_eq!(merged["origin"], "cli");
    let merged = with_title(Value::Null, "Only");
    assert_eq!(merged["title"], "Only");
}

#[test]
fn content_input_accepts_text_and_parts() {
    let text: ItemContentInput = serde_json::from_value(json!("hi")).unwrap();
    assert_eq!(text.text(), "hi");
    let parts: ItemContentInput = serde_json::from_value(json!([
        { "type": "input_text", "text": "a" },
        { "type": "input_text", "text": "b" }
    ]))
    .unwrap();
    assert_eq!(parts.text(), "a\nb");
}
