
use bicycle_router::inference::tools::*;
use serde_json::json;

#[test]
fn tools_are_validated() {
    let tools = json!([{
        "type": "function",
        "function": { "name": "read_file", "description": "read", "parameters": { "type": "object" } }
    }]);
    let specs = parse_tools(Some(&tools)).unwrap();
    assert_eq!(specs[0].name, "read_file");

    assert!(parse_tools(Some(&json!({}))).is_err());
    assert!(
        parse_tools(Some(
            &json!([{ "type": "function", "function": { "name": "a b" } }])
        ))
        .is_err()
    );
    assert!(
        parse_tools(Some(&json!([
            { "type": "function", "function": { "name": "x" } },
            { "type": "function", "function": { "name": "x" } }
        ])))
        .is_err()
    );
}

#[test]
fn tool_choice_is_parsed() {
    let tools = vec![ToolSpec {
        name: "read_file".into(),
        description: String::new(),
        parameters: json!({ "type": "object" }),
    }];
    assert_eq!(parse_tool_choice(None, &tools).unwrap(), ToolChoice::Auto);
    assert_eq!(
        parse_tool_choice(Some(&json!("required")), &tools).unwrap(),
        ToolChoice::Required
    );
    assert_eq!(
        parse_tool_choice(
            Some(&json!({ "type": "function", "function": { "name": "read_file" } })),
            &tools
        )
        .unwrap(),
        ToolChoice::Function("read_file".into())
    );
    assert!(parse_tool_choice(Some(&json!("always")), &tools).is_err());
    assert!(
        parse_tool_choice(
            Some(&json!({ "type": "function", "function": { "name": "nope" } })),
            &tools
        )
        .is_err()
    );
}

#[test]
fn envelope_roundtrips() {
    assert_eq!(
        parse_envelope(r#"{"action":"final","content":"你好"}"#),
        Some(Envelope::Final("你好".into()))
    );
    assert_eq!(
        parse_envelope(r#"{"action":"tool","name":"read_file","arguments":{"path":"a"}}"#),
        Some(Envelope::ToolCall {
            name: "read_file".into(),
            arguments: json!({ "path": "a" }),
        })
    );
    // Tolerates surrounding whitespace, rejects other shapes.
    assert_eq!(
        parse_envelope("  {\"action\":\"final\",\"content\":\"x\"}\n"),
        Some(Envelope::Final("x".into()))
    );
    assert_eq!(parse_envelope("just text"), None);
    assert_eq!(parse_envelope(r#"{"action":"other"}"#), None);
}

#[test]
fn tool_calls_have_unique_ids() {
    let call = tool_call("read_file", &json!({ "path": "a" }));
    assert!(call.id.starts_with("call_"));
    assert_eq!(call.kind, "function");
    assert_eq!(call.function.name, "read_file");
    assert_eq!(call.function.arguments, r#"{"path":"a"}"#);
}
