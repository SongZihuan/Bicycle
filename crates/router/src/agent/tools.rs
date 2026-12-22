//! Tool calling protocol prompt for the router-side agent and OpenAI surface.
//!
//! The worker protocol has no native tool-call channel, so the router speaks
//! a tiny JSON envelope instead, enforced with a GBNF grammar
//! ([`crate::inference::grammar::tool_envelope_grammar`]):
//!
//! - `{"action":"tool","name":"read_file","arguments":{...}}`
//! - `{"action":"final","content":"..."}`
//!
//! The envelope types and parsers live in [`crate::inference::tools`] and are
//! re-exported here so existing `agent::tools` callers keep working.

pub use crate::inference::tools::{
    Envelope, ToolChoice, ToolChoiceError, ToolSpec, ToolSpecError, parse_envelope,
    parse_tool_choice, parse_tools, tool_call,
};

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

/// Put the tool protocol at the very front of the prompt, merging into an
/// existing leading system message when there is one.
pub fn prepend_protocol(messages: &mut Vec<bicycle_protocol::v1::ChatMessage>, specs: &[ToolSpec]) {
    let protocol = protocol_prompt(specs);
    match messages.first_mut() {
        Some(first) if first.role == "system" => {
            first.content = format!("{protocol}\n\n{}", first.content);
        }
        _ => messages.insert(
            0,
            bicycle_protocol::v1::ChatMessage {
                role: "system".to_owned(),
                content: protocol,
            },
        ),
    }
}
