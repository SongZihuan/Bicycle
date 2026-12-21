//! JSON payloads exchanged between the app process (`RemoteEngine`) and the
//! `:llm` process (`engine_service`).
//!
//! The AIDL surface only carries strings, so one `WireGenerate` describes a
//! full generation request and one JSON event describes each reply.

use bicycle_protocol::v1::{ChatMessage, SamplingParams};
use bicycle_worker_core::engine::GenerateInput;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WireSampling {
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: u32,
    pub repeat_penalty: f32,
    pub seed: u64,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireGenerate {
    pub model_id: String,
    /// Chat session id, used for KV reuse decisions.
    #[serde(default)]
    pub session_id: String,
    pub messages: Vec<WireMessage>,
    #[serde(default)]
    pub sampling: WireSampling,
    #[serde(default)]
    pub grammar: String,
    #[serde(default)]
    pub chat_template: String,
}

impl WireGenerate {
    pub fn from_input(input: &GenerateInput<'_>) -> Self {
        Self {
            model_id: input.model_id.to_owned(),
            session_id: input.session_id.to_owned(),
            messages: input
                .messages
                .iter()
                .map(|message| WireMessage {
                    role: message.role.clone(),
                    content: message.content.clone(),
                })
                .collect(),
            sampling: WireSampling {
                temperature: input.sampling.temperature,
                top_p: input.sampling.top_p,
                top_k: input.sampling.top_k,
                repeat_penalty: input.sampling.repeat_penalty,
                seed: input.sampling.seed,
                max_tokens: input.sampling.max_tokens,
            },
            grammar: input.grammar.unwrap_or_default().to_owned(),
            chat_template: input.chat_template.unwrap_or_default().to_owned(),
        }
    }

    pub fn sampling(&self) -> SamplingParams {
        SamplingParams {
            temperature: self.sampling.temperature,
            top_p: self.sampling.top_p,
            top_k: self.sampling.top_k,
            repeat_penalty: self.sampling.repeat_penalty,
            seed: self.sampling.seed,
            max_tokens: self.sampling.max_tokens,
        }
    }

    pub fn chat_messages(&self) -> Vec<ChatMessage> {
        self.messages
            .iter()
            .map(|message| ChatMessage {
                role: message.role.clone(),
                content: message.content.clone(),
            })
            .collect()
    }

    pub fn grammar(&self) -> Option<&str> {
        (!self.grammar.is_empty()).then_some(self.grammar.as_str())
    }

    pub fn chat_template(&self) -> Option<&str> {
        (!self.chat_template.is_empty()).then_some(self.chat_template.as_str())
    }
}
