//! Unit tests extracted from `src/` module `tuning`.
//! Source module: `tuning`

use bicycle_worker_llama::tuning::GIB;
use bicycle_worker_llama::tuning::MIB;
use bicycle_worker_llama::tuning::MIN_CTX;
use bicycle_worker_llama::tuning::ModelFacts;
use bicycle_worker_llama::tuning::initial_load_mode;
use bicycle_worker_llama::tuning::memory_budget;
use bicycle_worker_llama::tuning::plan;
use bicycle_worker_llama::{KvCacheType, ModelLoadMode};

fn stories_3b() -> ModelFacts {
    ModelFacts {
        weights_bytes: 1900 * MIB,
        n_layer: 28,
        n_head: 24,
        n_head_kv: 8,
        n_embd: 3072,
        n_ctx_train: 32768,
    }
}

fn llama_7b() -> ModelFacts {
    ModelFacts {
        weights_bytes: 4300 * MIB,
        n_layer: 32,
        n_head: 32,
        n_head_kv: 8,
        n_embd: 4096,
        n_ctx_train: 32768,
    }
}

#[test]
fn budget_keeps_thirty_percent_headroom() {
    assert_eq!(memory_budget(10 * GIB), 7 * GIB);
}

#[test]
fn kv_sizing_matches_gqa_math() {
    let model = llama_7b();
    // 32 layers * 8 KV heads * 128 head dim = 32768 elements per tensor.
    assert_eq!(model.kv_bytes_per_token(KvCacheType::F16), 131_072);
    assert_eq!(model.kv_bytes_per_token(KvCacheType::Q8_0), 69_632);
    assert_eq!(model.kv_bytes_per_token(KvCacheType::Q4_0), 36_864);
}

#[test]
fn small_model_keeps_requested_context_on_a_8gb_phone() {
    let plan = plan(8192, stories_3b(), 8 * GIB, false);

    assert_eq!(plan.kv_type, KvCacheType::Q8_0);
    assert_eq!(plan.n_ctx, 8192);
    assert_eq!(plan.load_mode, ModelLoadMode::Mlock);
    assert_eq!(plan.n_ubatch, 256);
    assert_eq!(plan.n_batch, 1024);
    assert_eq!(plan.n_gpu_layers, 0);
    assert_eq!(plan.budget_bytes, memory_budget(8 * GIB));
}

#[test]
fn oversized_model_falls_back_to_small_context_and_mmap() {
    let plan = plan(8192, llama_7b(), 4 * GIB, false);

    assert_eq!(plan.kv_type, KvCacheType::Q4_0);
    assert_eq!(plan.n_ctx, MIN_CTX);
    assert_eq!(plan.load_mode, ModelLoadMode::Mmap);
    assert_eq!(plan.n_ubatch, 128);
}

#[test]
fn q4_kv_is_chosen_when_q8_holds_less_than_half() {
    // 7B on 7GB available: Q8 cannot hold half of 8192, Q4 holds more.
    let plan = plan(8192, llama_7b(), 7 * GIB, false);

    assert_eq!(plan.kv_type, KvCacheType::Q4_0);
    assert!(
        plan.n_ctx > 4096,
        "Q4 should buy more than half: {}",
        plan.n_ctx
    );
    assert!(plan.n_ctx < 8192);
}

#[test]
fn context_is_capped_by_the_training_window() {
    let mut model = stories_3b();
    model.n_ctx_train = 4096;
    let plan = plan(32768, model, 16 * GIB, false);

    assert_eq!(plan.n_ctx, 4096);
}

#[test]
fn requested_context_wins_when_it_is_smaller() {
    let plan = plan(1024, llama_7b(), 16 * GIB, false);

    assert_eq!(plan.n_ctx, 1024);
    assert_eq!(plan.kv_type, KvCacheType::Q8_0);
}

#[test]
fn gpu_offload_covers_every_layer_plus_output() {
    let plan = plan(4096, stories_3b(), 8 * GIB, true);

    assert_eq!(plan.n_gpu_layers, 29);
}

#[test]
fn initial_load_mode_pins_only_when_it_fits() {
    assert_eq!(initial_load_mode(2 * GIB, 8 * GIB), ModelLoadMode::Mlock);
    assert_eq!(initial_load_mode(6 * GIB, 8 * GIB), ModelLoadMode::Mmap);
}

#[test]
fn zero_memory_or_metadata_does_not_panic() {
    let model = ModelFacts {
        weights_bytes: 0,
        n_layer: 0,
        n_head: 0,
        n_head_kv: 0,
        n_embd: 0,
        n_ctx_train: 0,
    };
    let plan = plan(8192, model, 0, false);

    // A zero-sized KV shape cannot be trusted, so the request is kept
    // rather than silently capped; the context allocation reports OOM.
    assert_eq!(plan.n_ctx, 8192);
    assert_eq!(plan.kv_type, KvCacheType::Q8_0);
    assert_eq!(plan.load_mode, ModelLoadMode::Mmap);
}
