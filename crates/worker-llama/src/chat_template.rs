//! Hugging Face-style Jinja chat templates, rendered in Rust.
//!
//! llama.cpp's C API only recognizes a fixed list of templates. Real GGUFs
//! (and the protocol's `chat_template_override`) carry arbitrary Jinja, so the
//! engine renders it with minijinja first and falls back to the C API when a
//! template uses something minijinja cannot evaluate.
//!
//! Only the variables HF templates conventionally read are provided:
//! `messages` (role/content), `bos_token`, `eos_token` and
//! `add_generation_prompt`. Undefined variables render as empty (lenient
//! mode), matching Python Jinja's default.

use bicycle_protocol::v1::ChatMessage;
use minijinja::{Environment, UndefinedBehavior, context};

/// A compiled chat template.
pub struct ChatTemplate {
    env: Environment<'static>,
}

#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    #[error("template: {0}")]
    Compile(#[source] minijinja::Error),
    #[error("render: {0}")]
    Render(#[source] minijinja::Error),
}

impl ChatTemplate {
    pub fn new(template: &str) -> Result<Self, TemplateError> {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Lenient);
        env.add_template_owned("chat", template.to_owned())
            .map_err(TemplateError::Compile)?;
        Ok(Self { env })
    }

    /// Render the messages into a prompt ready for tokenization.
    pub fn render(
        &self,
        messages: &[ChatMessage],
        bos_token: &str,
        eos_token: &str,
    ) -> Result<String, TemplateError> {
        let template = self
            .env
            .get_template("chat")
            .map_err(TemplateError::Compile)?;
        let messages: Vec<serde_json::Value> = messages
            .iter()
            .map(|message| {
                serde_json::json!({
                    "role": message.role,
                    "content": message.content,
                })
            })
            .collect();
        let messages = minijinja::Value::from(minijinja::value::Serde(&messages));
        template
            .render(context! {
                messages => messages,
                bos_token => bos_token,
                eos_token => eos_token,
                add_generation_prompt => true,
            })
            .map_err(TemplateError::Render)
    }
}
