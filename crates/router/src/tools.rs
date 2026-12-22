//! Tool calling for the OpenAI-compatible surface.
//!
//! The worker protocol has no native tool-call channel, so the router speaks
//! a tiny JSON envelope instead, enforced with a GBNF grammar
//! ([`crate::grammar::tool_envelope_grammar`]):
//!
//! - `{"action":"tool","name":"read_file","arguments":{...}}`
//! - `{"action":"final","content":"..."}`
//!
//! The envelope is converted to standard OpenAI `tool_calls` on the way out,
//! and client-sent tool history is flattened back into plain messages on the
//! way in. Tool execution stays on the client in this mode (standard OpenAI
//! semantics); a router-side loop can execute the same envelope later.

use bicycle_protocol::openai::{FunctionCall, ToolCall};
use serde_json::Value;

/// One tool offered by the client.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: Value,
}

/// What the client allows this turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolChoice {
    /// The model decides between tools and a final answer.
    Auto,
    /// Tools are ignored entirely.
    None,
    /// At least one tool call is required.
    Required,
    /// Only this tool may be called.
    Function(String),
}

/// A parsed model reply.
#[derive(Debug, Clone, PartialEq)]
pub enum Envelope {
    Final(String),
    ToolCall { name: String, arguments: Value },
}

/// Parse the OpenAI `tools` array; empty/absent means no tools.
pub fn parse_tools(value: Option<&Value>) -> Result<Vec<ToolSpec>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let entries = value.as_array().ok_or("`tools` must be an array")?;
    let mut specs: Vec<ToolSpec> = Vec::new();
    for entry in entries {
        let kind = entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("function");
        if kind != "function" {
            return Err(format!("unsupported tool type {kind:?}"));
        }
        let function = entry
            .get("function")
            .ok_or("tool entry is missing `function`")?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or("`function.name` is required")?;
        if !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return Err(format!("invalid tool name {name:?}"));
        }
        if specs.iter().any(|spec| spec.name == name) {
            return Err(format!("duplicate tool name {name:?}"));
        }
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let parameters = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
        specs.push(ToolSpec {
            name: name.to_owned(),
            description,
            parameters,
        });
    }
    Ok(specs)
}

/// Parse `tool_choice` against the offered tools.
pub fn parse_tool_choice(value: Option<&Value>, tools: &[ToolSpec]) -> Result<ToolChoice, String> {
    let Some(value) = value else {
        return Ok(ToolChoice::Auto);
    };
    match value {
        Value::Null => Ok(ToolChoice::Auto),
        Value::String(choice) => match choice.as_str() {
            "auto" => Ok(ToolChoice::Auto),
            "none" => Ok(ToolChoice::None),
            "required" => Ok(ToolChoice::Required),
            other => Err(format!("unsupported `tool_choice` {other:?}")),
        },
        Value::Object(_) => {
            let name = value
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .ok_or("`tool_choice.function.name` is required")?;
            if !tools.iter().any(|tool| tool.name == name) {
                return Err(format!("`tool_choice` names unknown tool {name:?}"));
            }
            Ok(ToolChoice::Function(name.to_owned()))
        }
        other => Err(format!("invalid `tool_choice`: {other}")),
    }
}

/// System prompt describing the envelope and the available tools.
pub fn protocol_prompt(tools: &[ToolSpec]) -> String {
    let mut prompt = String::from("【工具调用协议】\n你可以使用以下工具：\n");
    for tool in tools {
        prompt.push_str(&format!(
            "- {}：{}\n  参数 Schema：{}\n",
            tool.name, tool.description, tool.parameters
        ));
    }
    prompt.push_str(
        "每轮只输出一个紧凑 JSON 对象（单行、无多余空格、不要 Markdown 代码块），二选一：\n\
         调用工具：{\"action\":\"tool\",\"name\":\"<工具名>\",\"arguments\":{...}}\n\
         直接回答：{\"action\":\"final\",\"content\":\"<回答>\"}\n\
         不需要工具时直接回答。调用工具后等待工具结果，再继续。",
    );
    prompt
}

/// Parse a model reply; `None` means it did not follow the envelope.
pub fn parse_envelope(text: &str) -> Option<Envelope> {
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    match value.get("action")?.as_str()? {
        "final" => Some(Envelope::Final(value.get("content")?.as_str()?.to_owned())),
        "tool" => Some(Envelope::ToolCall {
            name: value.get("name")?.as_str()?.to_owned(),
            arguments: value
                .get("arguments")
                .cloned()
                .unwrap_or(Value::Object(Default::default())),
        }),
        _ => None,
    }
}

/// Convert an envelope tool call to the OpenAI wire shape.
pub fn tool_call(name: &str, arguments: &Value) -> ToolCall {
    ToolCall {
        id: format!("call_{}", bicycle_protocol::session::new_request_id()),
        kind: "function".into(),
        function: FunctionCall {
            name: name.to_owned(),
            arguments: arguments.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
}
