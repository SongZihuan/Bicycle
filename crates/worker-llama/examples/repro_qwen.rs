use std::sync::atomic::{AtomicBool, Ordering};

use bicycle_protocol::config::{KvType, LoadConfig};
use bicycle_protocol::v1::{ChatMessage, SamplingParams};
use bicycle_worker_core::engine::{Engine, GenerateInput};
use bicycle_worker_llama::{KvCacheType, LlamaEngine, LoadTuning, ModelLoadMode};

fn run_case(label: &str, kv: KvCacheType, mult_turn: bool) {
    let mut engine = LlamaEngine::new("/tmp/qwen-llama-test");
    engine.set_tuning(LoadTuning {
        auto: false,
        n_threads: Some(8),
        n_threads_batch: Some(7),
        kv_type: Some(kv),
        n_ctx_cap: Some(8192),
        load_mode: Some(ModelLoadMode::Mmap),
        n_gpu_layers: Some(0),
    });
    let mut cfg = LoadConfig::no_overrides();
    cfg.n_ctx = 8192;
    cfg.kv_type = match kv {
        KvCacheType::F16 => KvType::F16,
        KvCacheType::Q8_0 => KvType::Q8_0,
        KvCacheType::Q4_0 => KvType::Q4_0,
    };
    engine.load("qwen2.5-1.5b-instruct-q4_k_m", &cfg).unwrap();
    eprintln!(
        "=== CASE {label} resolved={:?} ===",
        engine.resolved_params()
    );

    let session = format!("sess-{label}");
    let turns = if mult_turn {
        vec![
            "I am have aa 800g accounts?",
            "What do you think about that?",
        ]
    } else {
        vec!["Hello, who are you?"]
    };
    let mut history: Vec<ChatMessage> = Vec::new();
    for (i, user) in turns.iter().enumerate() {
        history.push(ChatMessage {
            role: "user".into(),
            content: (*user).into(),
        });
        let sampling = SamplingParams {
            temperature: 0.0,
            top_p: 1.0,
            top_k: 1,
            repeat_penalty: 1.1,
            seed: 0,
            max_tokens: 80,
        };
        let mut out = String::new();
        let abort = AtomicBool::new(false);
        let mut reused = 0u32;
        let res = engine.generate(
            GenerateInput {
                model_id: "qwen2.5-1.5b-instruct-q4_k_m",
                session_id: &session,
                messages: &history,
                sampling: &sampling,
                grammar: None,
                chat_template: None,
            },
            &abort,
            &mut |st| {
                reused = st.reused_tokens;
            },
            &mut |t| {
                out.push_str(&t.text);
                true
            },
        );
        match res {
            Ok(stats) => println!(
                "[{label} turn {}] prompt={} reused_kv={} -> {:?}",
                i, stats.prompt_tokens, reused, out
            ),
            Err(e) => println!("[{label} turn {}] ERROR: {e}", i),
        }
        let _ = Ordering::Relaxed;
        history.push(ChatMessage {
            role: "assistant".into(),
            content: out.clone(),
        });
    }

    // Also test default sampling temperature 0.7 single turn after cold load? (fresh session avoids prefix)
    let sampling = SamplingParams {
        temperature: 0.7,
        top_p: 0.95,
        top_k: 40,
        repeat_penalty: 1.1,
        seed: 0,
        max_tokens: 120,
    };
    let msgs = [ChatMessage {
        role: "user".into(),
        content: "Hello, who are you?".into(),
    }];
    let mut out = String::new();
    let abort = AtomicBool::new(false);
    engine
        .generate(
            GenerateInput {
                model_id: "qwen2.5-1.5b-instruct-q4_k_m",
                session_id: "fresh-default",
                messages: &msgs,
                sampling: &sampling,
                grammar: None,
                chat_template: None,
            },
            &abort,
            &mut |_| {},
            &mut |t| {
                out.push_str(&t.text);
                true
            },
        )
        .unwrap();
    println!("[{label} default sampling] -> {:?}", out);
}

fn main() {
    run_case("q4kv_single", KvCacheType::Q4_0, false);
    run_case("q4kv_multiturn", KvCacheType::Q4_0, true);
    run_case("f16kv_multiturn", KvCacheType::F16, true);
}
