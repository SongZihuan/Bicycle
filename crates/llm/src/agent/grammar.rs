//! GBNF grammars for constrained decoding.
//!
//! The worker samples with a grammar when `GenerateRequest.grammar_gbnf` is
//! set, which lets the router guarantee machine-readable output from small
//! models: valid JSON for `response_format`, and a fixed tool-call envelope
//! when `tools` are offered.

use serde_json::Value;

use super::tools::{ToolChoice, ToolSpec};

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

fn envelope_grammar(tools: &[ToolSpec], choice: &ToolChoice, allow_final: bool) -> String {
    // One alternative per tool so GBNF constrains `arguments` by that tool's
    // own JSON Schema (required keys + property types), not generic JSON.
    // Small models otherwise frequently omit required fields or emit wrong
    // types even when the envelope itself is valid. Schemas that cannot be
    // compiled fall back to a generic JSON object for that tool only.
    let selected: Vec<(&str, Value)> = match choice {
        ToolChoice::Function(name) => {
            let params = tools
                .iter()
                .find(|tool| &tool.name == name)
                .map(|tool| tool.parameters.clone())
                .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
            vec![(name.as_str(), params)]
        }
        _ => tools
            .iter()
            .map(|tool| (tool.name.as_str(), tool.parameters.clone()))
            .collect(),
    };

    let mut builder = SchemaBuilder::default();
    let mut tool_alternatives = Vec::new();
    for (name, parameters) in &selected {
        let args_rule = builder
            .schema(parameters)
            .unwrap_or_else(|_| "json-object".to_owned());
        let name_lit = literal(&serde_json::to_string(name).expect("tool name is a string"));
        tool_alternatives.push(format!(
            r#""{{\"action\":\"tool\",\"name\":" {name_lit} ",\"arguments\":" {args_rule} "}}""#
        ));
    }

    // `final_rule` is interpolated by name (not passed through format! itself),
    // so it must use a single `{`.
    let final_rule = r#""{\"action\":\"final\",\"content\":" json-string "}""#;
    let root = match (allow_final, tool_alternatives.is_empty()) {
        (true, false) => "root ::= final | tool-call\nfinal ::= ".to_owned() + final_rule + "\n",
        (true, true) => "root ::= final\nfinal ::= ".to_owned() + final_rule + "\n",
        (false, _) => "root ::= tool-call\n".to_owned(),
    };
    let tool_section = if tool_alternatives.is_empty() {
        String::new()
    } else {
        format!("tool-call ::= {}\n", tool_alternatives.join(" | "))
    };
    let mut rules = builder.rules.join("\n");
    if !rules.is_empty() {
        rules.push('\n');
    }
    format!("{JSON_RULES}\n{rules}{root}{tool_section}")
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
        body.push_str(r#" ws "}""#);
        Ok(self.add(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::{ToolChoice, ToolSpec};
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
    fn envelope_grammar_binds_each_tools_parameter_schema() {
        let specs = vec![
            ToolSpec {
                name: "read_file".into(),
                description: String::new(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_lines": { "type": "integer" }
                    },
                    "required": ["path"]
                }),
            },
            ToolSpec {
                name: "kb_search".into(),
                description: String::new(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "top_k": { "type": "integer" },
                        "query": { "type": "string" }
                    },
                    "required": ["query", "top_k"]
                }),
            },
        ];
        let grammar = tool_envelope_grammar(&specs, &ToolChoice::Auto);
        assert!(grammar.contains("root ::= final | tool-call"));
        // Two distinct tool alternatives, each with its own argument rule.
        let tool_line = grammar
            .lines()
            .find(|line| line.starts_with("tool-call ::="))
            .expect("tool-call rule exists");
        assert_eq!(tool_line.matches("|").count(), 1, "{tool_line}");
        // read_file path is a json-string rule; kb_search has integer top_k.
        assert!(grammar.contains("json-string"));
        assert!(grammar.contains("json-int"));
        // Regression guard for `s0ws`: every reference on a rule RHS (outside
        // string literals and char classes) must resolve to a defined rule.
        let defined: std::collections::HashSet<&str> = grammar
            .lines()
            .filter_map(|line| line.split_once("::="))
            .map(|(lhs, _)| lhs.trim())
            .collect();
        for line in grammar.lines().filter(|line| line.contains("::=")) {
            let rhs = line.split_once("::=").unwrap().1;
            let mut stripped = String::new();
            let (mut in_lit, mut in_class, mut escaped) = (false, false, false);
            for ch in rhs.chars() {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if in_lit {
                    if ch == '"' {
                        in_lit = false;
                    }
                } else if in_class {
                    if ch == ']' {
                        in_class = false;
                    }
                } else if ch == '"' {
                    in_lit = true;
                } else if ch == '[' {
                    in_class = true;
                } else {
                    stripped.push(ch);
                }
            }
            for token in stripped.split(|c: char| !c.is_alphanumeric() && c != '-') {
                if token != "root" && !token.is_empty() {
                    assert!(defined.contains(token), "undefined GBNF rule `{token}` in:\n{grammar}");
                }
            }
        }
    }

    #[test]
    fn empty_tools_grammar_still_allows_final_only() {
        let grammar = tool_envelope_grammar(&[], &ToolChoice::Auto);
        assert!(grammar.contains("root ::= final\n"));
        assert!(!grammar.contains("tool-call ::="));
    }
}
