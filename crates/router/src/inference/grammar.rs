//! GBNF grammars for constrained decoding.
//!
//! The implementation lives in `bicycle-llm` together with the tool envelope
//! it constrains; this module keeps the historical
//! `crate::inference::grammar` path working for the router's provider API.

pub use bicycle_llm::agent::grammar::*;

// Router OpenAI/Anthropic/Responses tool contract: generic prompt (no built-in
// KB-agent rules) plus single- or multi-call JSON envelopes.
const ROUTER_JSON_RULES: &str = r#"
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

/// Grammar for local tool calling on the router's `/v1` endpoints.
///
/// Supports three forms (key order fixed so streaming can parse incrementally):
/// - `{"action":"final","content":"..."}`
/// - `{"action":"tool","name":"...","arguments":{...}}`
/// - `{"action":"tool","calls":[{"name":"...","arguments":{...}}, ...]}` (when
///   `allow_parallel` is true)
pub fn router_tool_grammar(
    tools: &[bicycle_llm::agent::tools::ToolSpec],
    choice: &bicycle_llm::agent::tools::ToolChoice,
    allow_parallel: bool,
) -> String {
    use bicycle_llm::agent::tools::ToolChoice;
    let allow_final = matches!(choice, ToolChoice::Auto | ToolChoice::None);
    let names: Vec<&str> = match choice {
        ToolChoice::Function(name) => vec![name.as_str()],
        _ => tools.iter().map(|tool| tool.name.as_str()).collect(),
    };
    let name_rule = names
        .iter()
        .map(|name| {
            let lit = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned());
            let mut quoted = String::from("\"");
            for ch in lit.chars() {
                match ch {
                    '\\' => quoted.push_str("\\\\"),
                    '"' => quoted.push_str("\\\""),
                    other => quoted.push(other),
                }
            }
            quoted.push('"');
            quoted
        })
        .collect::<Vec<_>>()
        .join(" | ");

    // Interpolated by name below (not via format! itself): single `{`, no `}}`.
    let final_rule = r#""{\"action\":\"final\",\"content\":" json-string "}""#;
    let single_tool = format!(
        r#""{{\"action\":\"tool\",\"name\":" ({name_rule}) ",\"arguments\":" json-value "}}""#
    );
    let call_item = format!(r#""{{\"name\":" ({name_rule}) ",\"arguments\":" json-value "}}""#);
    let multi_tool = format!(
        r#""{{\"action\":\"tool\",\"calls\":[" ws {call_item} ( ws \",\" ws {call_item} )* ws "]}}""#
    );

    let root = match (allow_final, allow_parallel) {
        (true, true) => "final | tool-single | tool-multi",
        (true, false) => "final | tool-single",
        (false, true) => "tool-single | tool-multi",
        (false, false) => "tool-single",
    };
    format!(
        "{ROUTER_JSON_RULES}\nroot ::= {root}\nfinal ::= {final_rule}\ntool-single ::= {single_tool}\ntool-multi ::= {multi_tool}\ncall-item ::= {call_item}\n"
    )
}
