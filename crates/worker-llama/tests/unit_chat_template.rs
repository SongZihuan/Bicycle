
use bicycle_protocol::v1::ChatMessage;
use bicycle_worker_llama::chat_template::*;

fn messages() -> Vec<ChatMessage> {
    vec![
        ChatMessage {
            role: "system".into(),
            content: "You are terse.".into(),
        },
        ChatMessage {
            role: "user".into(),
            content: "Hello".into(),
        },
    ]
}

/// ChatML, used by Qwen and many others.
#[test]
fn renders_chatml_with_generation_prompt() {
    let template = r"{% for message in messages %}{% if message['role'] == 'system' %}<|im_start|>system
{{ message['content'] }}<|im_end|>
{% else %}<|im_start|>user
{{ message['content'] }}<|im_end|>
{% endif %}{% endfor %}{% if add_generation_prompt %}<|im_start|>assistant
{% endif %}";
    let rendered = ChatTemplate::new(template)
        .unwrap()
        .render(&messages(), "<s>", "</s>")
        .unwrap();
    assert_eq!(
        rendered,
        "<|im_start|>system\nYou are terse.<|im_end|>\n<|im_start|>user\nHello<|im_end|>\n<|im_start|>assistant\n"
    );
}

#[test]
fn exposes_bos_and_handles_undefined() {
    let template = "{{ bos_token }}{% for m in messages %}{{ m['role'] }}: {{ m['content'] }}\n{% endfor %}{{ missing_variable }}";
    let rendered = ChatTemplate::new(template)
        .unwrap()
        .render(&messages(), "<|begin|>", "<|end|>")
        .unwrap();
    assert!(rendered.starts_with("<|begin|>system: You are terse."));
    assert!(rendered.ends_with('\n'));
}

#[test]
fn invalid_template_is_reported() {
    assert!(matches!(
        ChatTemplate::new("{% for %}"),
        Err(TemplateError::Compile(_))
    ));
}
