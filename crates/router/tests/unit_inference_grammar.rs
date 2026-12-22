
use bicycle_router::inference::grammar::*;
use bicycle_router::inference::tools::ToolChoice;
use bicycle_router::inference::tools::ToolSpec;
use serde_json::json;

fn tool(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        parameters: json!({ "type": "object" }),
    }
}

#[test]
fn json_grammar_has_a_root() {
    let grammar = json_value_grammar();
    assert!(grammar.contains("root ::= json-value"));
    assert!(grammar.contains("json-object ::="));
}

#[test]
fn schema_grammar_builds_objects_and_enums() {
    let schema = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string" },
            "age": { "type": "integer" },
            "level": { "enum": ["junior", "senior"] }
        },
        "required": ["name", "level"]
    });
    let grammar = json_schema_grammar(&schema).unwrap();
    assert!(grammar.contains("root ::= s"));
    // The `level` enum becomes a literal alternation.
    assert!(grammar.contains(r#""\"junior\"" | "\"senior\"""#));
    assert!(grammar.contains(r#"ws "}""#));
}

#[test]
fn envelope_grammar_respects_tool_choice() {
    let tools = [tool("read_file"), tool("kb_search")];
    let auto = tool_envelope_grammar(&tools, &ToolChoice::Auto);
    assert!(auto.contains("root ::= final | tool-call"));
    assert!(auto.contains(r#"read_file"#));
    assert!(auto.contains(r#"kb_search"#));

    let required = tool_envelope_grammar(&tools, &ToolChoice::Required);
    assert!(required.contains("root ::= tool-call"));

    let named = tool_envelope_grammar(&tools, &ToolChoice::Function("read_file".into()));
    assert!(named.contains("root ::= tool-call"));
    assert!(!named.contains("kb_search"));
}
