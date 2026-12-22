//! Model-facing tool-calling contract: tool schemas, `tool_choice` policy,
//! the JSON reply envelope and its OpenAI wire conversion.
//!
//! Lives in `inference` (not `agent`) because constrained decoding
//! ([`crate::inference::grammar`]) and small-model tool selection
//! ([`crate::inference::routing`]) depend on it too.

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

/// Why a `tools` array failed validation.
#[derive(Debug, thiserror::Error)]
pub enum ToolSpecError {
    #[error("`tools` must be an array")]
    NotArray,
    #[error("unsupported tool type {kind:?}")]
    UnsupportedType { kind: String },
    #[error("tool entry is missing `function`")]
    MissingFunction,
    #[error("`function.name` is required")]
    MissingFunctionName,
    #[error("tool `name` is required")]
    MissingToolName,
    #[error("invalid tool name {name:?}")]
    InvalidName { name: String },
    #[error("duplicate tool name {name:?}")]
    DuplicateName { name: String },
}

/// Why a `tool_choice` value failed validation.
#[derive(Debug, thiserror::Error)]
pub enum ToolChoiceError {
    #[error("unsupported {label} {value:?}")]
    Unsupported { label: &'static str, value: String },
    #[error("{field} is required")]
    MissingField { field: &'static str },
    #[error("`tool_choice` names unknown tool {name:?}")]
    UnknownTool { name: String },
    #[error("invalid `tool_choice`: {value}")]
    Invalid { value: String },
}

/// Parse the OpenAI `tools` array; empty/absent means no tools.
pub fn parse_tools(value: Option<&Value>) -> Result<Vec<ToolSpec>, ToolSpecError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let entries = value.as_array().ok_or(ToolSpecError::NotArray)?;
    let mut specs: Vec<ToolSpec> = Vec::new();
    for entry in entries {
        let kind = entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("function");
        if kind != "function" {
            return Err(ToolSpecError::UnsupportedType {
                kind: kind.to_owned(),
            });
        }
        let function = entry
            .get("function")
            .ok_or(ToolSpecError::MissingFunction)?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or(ToolSpecError::MissingFunctionName)?;
        if !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return Err(ToolSpecError::InvalidName {
                name: name.to_owned(),
            });
        }
        if specs.iter().any(|spec| spec.name == name) {
            return Err(ToolSpecError::DuplicateName {
                name: name.to_owned(),
            });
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
pub fn parse_tool_choice(
    value: Option<&Value>,
    tools: &[ToolSpec],
) -> Result<ToolChoice, ToolChoiceError> {
    let Some(value) = value else {
        return Ok(ToolChoice::Auto);
    };
    match value {
        Value::Null => Ok(ToolChoice::Auto),
        Value::String(choice) => match choice.as_str() {
            "auto" => Ok(ToolChoice::Auto),
            "none" => Ok(ToolChoice::None),
            "required" => Ok(ToolChoice::Required),
            other => Err(ToolChoiceError::Unsupported {
                label: "`tool_choice`",
                value: other.to_owned(),
            }),
        },
        Value::Object(_) => {
            let name = value
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .ok_or(ToolChoiceError::MissingField {
                    field: "`tool_choice.function.name`",
                })?;
            if !tools.iter().any(|tool| tool.name == name) {
                return Err(ToolChoiceError::UnknownTool {
                    name: name.to_owned(),
                });
            }
            Ok(ToolChoice::Function(name.to_owned()))
        }
        other => Err(ToolChoiceError::Invalid {
            value: other.to_string(),
        }),
    }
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
