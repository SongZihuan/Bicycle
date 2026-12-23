//! Reproduction / verification of GBNF envelope constrained decoding on a real
//! model. Set `BICYCLE_TEST_MODELS_DIR` to a `<model_id>/<file>.gguf` parent dir
//! (defaults to `~/.bicycle/repo/models`) and optionally `BICYCLE_TEST_MODEL_ID`.

use std::{
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{SystemTime, UNIX_EPOCH},
};

use bicycle_llm::agent::tools::{
    ToolChoice, builtin_tool_specs, protocol_prompt,
};
use bicycle_protocol::{
    config::LoadConfig,
    v1::{ChatMessage, SamplingParams},
};
use bicycle_worker_core::engine::{Engine, GenerateInput};
use bicycle_worker_llama::LlamaEngine;

#[test]
fn phi4_mini_tool_envelope_grammar_does_not_crash_or_drift() {
    let home = std::env::var_os("HOME").unwrap();
    let models_dir = std::env::var_os("BICYCLE_TEST_MODELS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".bicycle/repo/models"));
    let model_id = std::env::var("BICYCLE_TEST_MODEL_ID")
        .unwrap_or_else(|_| "phi-4-mini-instruct-q4_k_m".to_owned());
    if !models_dir.join(&model_id).is_dir() {
        eprintln!("skipped: {} not found", models_dir.join(&model_id).display());
        return;
    }

    let mut engine = LlamaEngine::new(&models_dir);
    let n_ctx = std::env::var("BICYCLE_TEST_N_CTX")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4096);
    engine
        .load(
            &model_id,
            &LoadConfig {
                n_ctx,
                ..LoadConfig::default()
            },
        )
        .expect("load model");

    let specs = builtin_tool_specs();
    let grammar = bicycle_llm::agent::grammar::tool_envelope_grammar(&specs, &ToolChoice::Auto);
    eprintln!("=== grammar ===\n{grammar}\n=== end grammar ===");

    for run in 0..6 {
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: format!("【工作区规则（AGENTS.md）】\nworkspace root is evals/kb\n\n{}", protocol_prompt(&specs)),
            },
            ChatMessage {
                role: "user".into(),
                content: "工作空间有哪些文件".to_owned(),
            },
        ];
        let seed_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let sampling = SamplingParams {
            temperature: 0.8,
            top_p: 0.95,
            top_k: 40,
            repeat_penalty: 1.1,
            seed: 42 + run as u64 + (seed_nanos % 1000),
            max_tokens: 512,
        };
        let input = GenerateInput {
            model_id: &model_id,
            session_id: &format!("repro-{run}"),
            messages: &messages,
            sampling: &sampling,
            grammar: Some(&grammar),
            chat_template: None,
        };
        let abort = AtomicBool::new(false);
        let mut text = String::new();
        let stats = engine
            .generate(
                input,
                &abort,
                &mut |_| {},
                &mut |tok| {
                    text.push_str(&tok.text);
                    true
                },
            )
            .expect("generate");
        eprintln!("run {run}: {text:?} ({stats:?})");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON output");
        assert!(
            matches!(value.get("action").and_then(|v| v.as_str()), Some("tool") | Some("final")),
            "unexpected envelope: {text}"
        );
    }

    // Forced final branch (`ToolChoice::None`) also decodes without crashing.
    let final_grammar =
        bicycle_llm::agent::grammar::tool_envelope_grammar(&specs, &ToolChoice::None);
    for run in 0..2 {
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: format!("【工作区规则（AGENTS.md）】\nworkspace root is evals/kb\n\n{}", protocol_prompt(&specs)),
            },
            ChatMessage {
                role: "user".into(),
                content: "用一句话介绍你自己".to_owned(),
            },
        ];
        let sampling = SamplingParams {
            temperature: 0.8,
            top_p: 0.95,
            top_k: 40,
            repeat_penalty: 1.1,
            seed: 99 + run,
            max_tokens: 512,
        };
        let input = GenerateInput {
            model_id: &model_id,
            session_id: &format!("repro-final-{run}"),
            messages: &messages,
            sampling: &sampling,
            grammar: Some(&final_grammar),
            chat_template: None,
        };
        let abort = AtomicBool::new(false);
        let mut text = String::new();
        engine
            .generate(
                input,
                &abort,
                &mut |_| {},
                &mut |tok| {
                    text.push_str(&tok.text);
                    true
                },
            )
            .expect("generate final");
        eprintln!("final run {run}: {text:?}");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid final JSON");
        assert_eq!(value.get("action").and_then(|v| v.as_str()), Some("final"));
    }
}
