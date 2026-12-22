//! GBNF grammars for constrained decoding.
//!
//! The worker samples with a grammar when `GenerateRequest.grammar_gbnf` is
//! set, which lets the router guarantee machine-readable output from small
//! models: valid JSON for `response_format`, and a fixed tool-call envelope
//! when `tools` are offered.

use serde_json::Value;

use crate::inference::tools::{ToolChoice, ToolSpec};

/// Why a JSON Schema could not be compiled into a GBNF grammar.
#[derive(Debug, thiserror::Error)]
pub enum GrammarError {
    #[error("`enum` must not be empty")]
    EmptyEnum,
    #[error("`{keyword}` must not be empty")]
    EmptyAlternatives { keyword: &'static str },
    #[error("unsupported schema type {ty:?}")]
    UnsupportedType { ty: String },
}

/// Base JSON rules shared by every generated grammar.
///
/// Kept free of a `root` rule so callers can define their own entry point.
const JSON_RULES: &str = r#"
json-value ::= json-object | json-array | json-string | json-number | "true" | "false" | "null"
json-object ::= "{" ws ( json-member ( ws "," ws json-member )* )? ws "}"
json-member ::= json-string ws ":" ws json-value
json-array ::= "[" ws ( json-value ( ws "," ws json-value )* )? ws "]"
json-string ::= "\"" json-chars "\""
json-chars ::= json-char*
json-char ::= [^"\\] | "\\" json-escape
json-escape ::= ["\\/bfnrt] | "u" hex hex hex hex
hex ::= [0-9a-fA-F]
json-number ::= "-"? json-int json-frac? json-exp?
json-int ::= "0" | [1-9] [0-9]*
json-frac ::= "." [0-9]+
json-exp ::= [eE] [+-]? [0-9]+
ws ::= [ \t\n\r]*
"#;

/// Grammar for any JSON value.
pub fn json_value_grammar() -> String {
    format!("{JSON_RULES}\nroot ::= json-value\n")
}

/// Grammar for JSON matching a (subset of) JSON Schema.
///
/// Supported: `type` (`object`, `array`, `string`, `number`, `integer`,
/// `boolean`, `null`), `properties`/`required`, `items`, `enum`, `const`,
/// `anyOf`/`oneOf`. Anything else degrades to a generic JSON value rather
/// than rejecting the request.
pub fn json_schema_grammar(schema: &Value) -> Result<String, GrammarError> {
    let mut builder = SchemaBuilder::default();
    let root = builder.schema(schema)?;
    Ok(format!(
        "{JSON_RULES}\n{}\nroot ::= {root}\n",
        builder.rules.join("\n")
    ))
}

/// Grammar for the tool-call envelope.
///
/// Every reply is one compact JSON object:
///
/// - `{"action":"tool","name":"<tool>","arguments":{...}}`
/// - `{"action":"final","content":"<answer>"}`
///
/// `tool_choice` narrows the grammar: `required`/`function` forbid a final
/// answer, so the model must call a tool.
pub fn tool_envelope_grammar(tools: &[ToolSpec], choice: &ToolChoice) -> String {
    let allow_final = matches!(choice, ToolChoice::Auto | ToolChoice::None);
    envelope_grammar(tools, choice, allow_final)
}

/// Envelope grammar for turns *after* at least one tool has already run.
///
/// `required` and `function` have been satisfied once, so `final` is allowed
/// (otherwise `auto_execute_tools` could never stop calling tools). A forced
/// `function` choice still restricts any further tool calls to that name.
pub fn tool_followup_grammar(tools: &[ToolSpec], choice: &ToolChoice) -> String {
    envelope_grammar(tools, choice, true)
}

fn envelope_grammar(tools: &[ToolSpec], choice: &ToolChoice, allow_final: bool) -> String {
    let names: Vec<&str> = match choice {
        ToolChoice::Function(name) => vec![name.as_str()],
        _ => tools.iter().map(|tool| tool.name.as_str()).collect(),
    };
    let name_rule = names
        .iter()
        .map(|name| literal(&serde_json::to_string(name).expect("tool name is a string")))
        .collect::<Vec<_>>()
        .join(" | ");
    // `{{`/`}}` are format escapes; the grammar itself has single braces.
    let final_rule = r#""{{\"action\":\"final\",\"content\":" json-string "}""#;
    let tool_rule = format!(
        r#""{{\"action\":\"tool\",\"name\":" ({name_rule}) ",\"arguments\":" json-value "}}""#
    );
    let root = if allow_final {
        "final | tool-call"
    } else {
        "tool-call"
    };
    format!("{JSON_RULES}\nroot ::= {root}\nfinal ::= {final_rule}\ntool-call ::= {tool_rule}\n")
}

/// Quote `text` as a GBNF literal (it matches exactly, escapes included).
fn literal(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Builds a grammar from a JSON Schema, naming each nested rule `sN`.
#[derive(Default)]
struct SchemaBuilder {
    rules: Vec<String>,
    next: usize,
}

impl SchemaBuilder {
    fn add(&mut self, body: impl Into<String>) -> String {
        let name = format!("s{}", self.next);
        self.next += 1;
        self.rules.push(format!("{name} ::= {}", body.into()));
        name
    }

    fn schema(&mut self, schema: &Value) -> Result<String, GrammarError> {
        if let Some(constant) = schema.get("const") {
            return Ok(self.add(literal(
                &serde_json::to_string(constant).expect("JSON is serializable"),
            )));
        }
        if let Some(values) = schema.get("enum").and_then(Value::as_array) {
            if values.is_empty() {
                return Err(GrammarError::EmptyEnum);
            }
            let alternatives = values
                .iter()
                .map(|value| literal(&serde_json::to_string(value).expect("JSON is serializable")))
                .collect::<Vec<_>>()
                .join(" | ");
            return Ok(self.add(alternatives));
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(options) = schema.get(key).and_then(Value::as_array) {
                if options.is_empty() {
                    return Err(GrammarError::EmptyAlternatives { keyword: key });
                }
                let alternatives = options
                    .iter()
                    .map(|option| self.schema(option))
                    .collect::<Result<Vec<_>, _>>()?
                    .join(" | ");
                return Ok(self.add(alternatives));
            }
        }
        match schema.get("type").and_then(Value::as_str) {
            Some("string") => Ok("json-string".into()),
            Some("number") => Ok("json-number".into()),
            Some("integer") => Ok("json-int".into()),
            Some("boolean") => Ok(self.add(r#""true" | "false""#)),
            Some("null") => Ok(self.add(r#""null""#)),
            Some("array") => {
                let item = match schema.get("items") {
                    Some(items) => self.schema(items)?,
                    None => "json-value".into(),
                };
                Ok(self.add(format!(
                    r#""[" ws ( {item} ( ws "," ws {item} )* )? ws "]""#
                )))
            }
            Some("object") => self.object(schema),
            Some(other) => Err(GrammarError::UnsupportedType {
                ty: other.to_owned(),
            }),
            None if schema.get("properties").is_some() => self.object(schema),
            None => Ok("json-value".into()),
        }
    }

    fn object(&mut self, schema: &Value) -> Result<String, GrammarError> {
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            return Ok("json-object".into());
        };
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|names| names.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut required_members = Vec::new();
        let mut optional_members = Vec::new();
        for (name, subschema) in properties {
            let value = self.schema(subschema)?;
            let key = literal(&serde_json::to_string(name).expect("property name is a string"));
            let member = self.add(format!("{key} ws \":\" ws {value}"));
            if required.contains(&name.as_str()) {
                required_members.push(member);
            } else {
                optional_members.push(member);
            }
        }

        let mut body = String::from(r#""{" ws "#);
        if required_members.is_empty() {
            if !optional_members.is_empty() {
                let optional = optional_members.join(" | ");
                body.push_str(&format!(
                    r#"( {optional} ( ws "," ws ( {optional} ) )* )? "#
                ));
            }
        } else {
            body.push_str(&required_members.join(r#" ws "," ws "#));
            if !optional_members.is_empty() {
                let optional = optional_members.join(" | ");
                body.push_str(&format!(r#" ( ws "," ws ( {optional} ) )* "#));
            }
        }
        body.push_str(r#"ws "}""#);
        Ok(self.add(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inference::tools::ToolChoice;
    use crate::inference::tools::ToolSpec;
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

    #[test]
    fn followup_grammar_allows_final_after_tool_choice_is_met() {
        let tools = [tool("read_file"), tool("kb_search")];
        let required = tool_followup_grammar(&tools, &ToolChoice::Required);
        assert!(required.contains("root ::= final | tool-call"));
        assert!(required.contains("kb_search"));

        let named = tool_followup_grammar(&tools, &ToolChoice::Function("read_file".into()));
        assert!(named.contains("root ::= final | tool-call"));
        assert!(named.contains("read_file"));
        assert!(!named.contains("kb_search"));
    }
}
