//! End-to-end check against a real GGUF model.
//!
//! Set `BICYCLE_TEST_MODEL` to a small `.gguf` file to run it; the test is
//! skipped otherwise so the suite works without downloaded weights:
//!
//! ```text
//! $env:BICYCLE_TEST_MODEL = "target/test-models/stories15M-q4_0.gguf"
//! cargo test -p bicycle-worker-llama --test real_model -- --nocapture
//! ```

use std::{
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{SystemTime, UNIX_EPOCH},
};

use bicycle_protocol::{
    config::LoadConfig,
    v1::{ChatMessage, FinishReason, SamplingParams},
};
use bicycle_worker_core::engine::{Engine, GenerateInput};
use bicycle_worker_llama::LlamaEngine;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-llama-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_load_config() -> LoadConfig {
    LoadConfig {
        n_ctx: 512,
        ..LoadConfig::default()
    }
}

#[test]
fn loads_and_generates_with_a_real_model() {
    let Some(model) = std::env::var_os("BICYCLE_TEST_MODEL") else {
        eprintln!("skipped: set BICYCLE_TEST_MODEL to a GGUF file");
        return;
    };
    let model = PathBuf::from(model);
    assert!(model.is_file(), "{} is not a file", model.display());

    // The engine resolves <models_dir>/<model_id>/*.gguf.
    let dir = temp_dir("e2e");
    let models = dir.join("models");
    let model_dir = models.join("test-model");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::copy(&model, model_dir.join("model.gguf")).unwrap();

    let mut engine = LlamaEngine::new(&models);
    engine
        .load("test-model", &test_load_config())
        .expect("load model");
    assert_eq!(engine.active_model(), Some("test-model"));
    assert!(engine.n_ctx() >= 512);

    engine.warmup().expect("warmup");

    let calibration = engine.calibrate_threads().expect("calibrate threads");
    eprintln!("calibration: {calibration:?}");
    assert!(calibration.n_threads >= 1);
    assert!(calibration.n_threads_batch >= 1);
    assert!(calibration.decode_tokens_per_sec > 0.0);
    assert!(calibration.prefill_tokens_per_sec > 0.0);

    let messages = vec![ChatMessage {
        role: "user".into(),
        content: "Once upon a time".into(),
    }];
    let sampling = SamplingParams {
        temperature: 0.8,
        top_p: 0.95,
        top_k: 40,
        repeat_penalty: 1.1,
        seed: 42,
        max_tokens: 16,
    };
    let input = GenerateInput {
        model_id: "test-model",
        session_id: "test-session",
        messages: &messages,
        sampling: &sampling,
        grammar: None,
        chat_template: None,
    };

    let abort = AtomicBool::new(false);
    let mut text = String::new();
    let stats = engine
        .generate(
            input,
            &abort,
            &mut |start| eprintln!("start: {start:?}"),
            &mut |token| {
                text.push_str(&token.text);
                true
            },
        )
        .expect("generate");

    eprintln!("generated {text:?} ({stats:?})");
    assert!(stats.prompt_tokens > 0);
    assert!(stats.completion_tokens > 0);
    assert!(!text.is_empty());
    assert!(matches!(
        stats.finish_reason,
        FinishReason::Stop | FinishReason::Length
    ));

    // A follow-up turn shares the first turn's prompt prefix, so its KV is
    // partly reused instead of being prefilled again.
    let follow_up = vec![
        ChatMessage {
            role: "user".into(),
            content: "Once upon a time".into(),
        },
        ChatMessage {
            role: "assistant".into(),
            content: text.clone(),
        },
        ChatMessage {
            role: "user".into(),
            content: "and then".into(),
        },
    ];
    let mut reused = 0u32;
    let follow_stats = engine
        .generate(
            GenerateInput {
                model_id: "test-model",
                session_id: "test-session",
                messages: &follow_up,
                sampling: &sampling,
                grammar: None,
                chat_template: None,
            },
            &abort,
            &mut |start| reused = start.reused_tokens,
            &mut |_token| true,
        )
        .expect("follow-up generate");
    eprintln!("follow-up reused {reused} tokens ({follow_stats:?})");
    assert!(reused > 0, "the second turn should reuse the KV prefix");

    engine.unload();
    assert_eq!(engine.active_model(), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missing_model_is_reported() {
    let dir = temp_dir("missing");
    let mut engine = LlamaEngine::new(&dir);
    let err = engine.load("nope", &test_load_config()).unwrap_err();
    assert!(matches!(
        err,
        bicycle_worker_core::engine::EngineError::ModelMissing(_)
    ));
    std::fs::remove_dir_all(dir).unwrap();
}
