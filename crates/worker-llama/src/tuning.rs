//! Memory-aware automatic load tuning for the llama.cpp engine.
//!
//! The Android worker sends an `auto` flag with every load. This module turns
//! the model's own metadata (weights, layers, KV shape) and the device's
//! available memory into the llama.cpp context parameters: KV precision,
//! context cap, batch sizes, weight residency and GPU offload.
//!
//! Everything here is pure arithmetic so it can be unit tested without
//! loading a model; [`crate::LlamaEngine::load`] supplies the FFI values.

use crate::{KvCacheType, ModelLoadMode};

/// Smallest context auto-tuning (and OOM retries) may shrink to. 4096 matches
/// the smallest context preset in the Android tuning UI and leaves room for a
/// tool protocol prompt plus several tool rounds. Explicit user requests below
/// this (e.g. 512-token embedding models) are still honored via `context_target`
/// and the OOM `retry_floor`.
pub const MIN_CTX: u32 = 4096;

/// Upper bound for the logical batch (prompt chunks are split to fit).
const MAX_BATCH: u32 = 2048;

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * MIB;

/// Share of `MemAvailable` the engine may plan with. The rest is headroom for
/// the UI process, page cache and the kernel's own reclaim.
const BUDGET_NUM: u64 = 7;
const BUDGET_DEN: u64 = 10;

/// KV + compute reserve assumed before the model is loaded and its real
/// metadata is known (only used to pick mlock vs mmap).
const INITIAL_RESERVE: u64 = GIB;

/// Memory-relevant facts read from a loaded GGUF model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelFacts {
    /// Weight bytes reported by llama.cpp (or the on-disk size when larger).
    pub weights_bytes: u64,
    pub n_layer: u32,
    pub n_head: u32,
    pub n_head_kv: u32,
    pub n_embd: u32,
    /// Context the model was trained for; 0 when unknown.
    pub n_ctx_train: u32,
}

impl ModelFacts {
    fn head_dim(self) -> u64 {
        u64::from(self.n_embd) / u64::from(self.n_head.max(1))
    }

    /// Bytes of K and V cache one token adds for `kv`.
    ///
    /// Each layer stores one K and one V tensor with
    /// `n_head_kv * head_dim` elements. Quantized types are blocked (32
    /// values per block), so the block count is rounded up per tensor.
    pub fn kv_bytes_per_token(self, kv: KvCacheType) -> u64 {
        // One K (or V) tensor per layer, blocked independently.
        let elements_per_tensor = u64::from(self.n_head_kv.max(1)).saturating_mul(self.head_dim());
        let bytes_per_tensor = match kv {
            KvCacheType::F16 => elements_per_tensor.saturating_mul(2),
            KvCacheType::Q8_0 => elements_per_tensor.div_ceil(32).saturating_mul(34),
            KvCacheType::Q4_0 => elements_per_tensor.div_ceil(32).saturating_mul(18),
        };
        // K and V, for every layer.
        bytes_per_tensor
            .saturating_mul(2)
            .saturating_mul(u64::from(self.n_layer))
    }
}

/// Parameters derived from the device and the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoPlan {
    pub n_ctx: u32,
    pub kv_type: KvCacheType,
    pub load_mode: ModelLoadMode,
    pub n_gpu_layers: i32,
    pub n_batch: u32,
    pub n_ubatch: u32,
    pub budget_bytes: u64,
}

/// Plan a load for `requested_ctx` on a device with `available_bytes` free.
///
/// `gpu_offload` reflects whether the linked llama.cpp has a GPU backend.
pub fn plan(
    requested_ctx: u32,
    model: ModelFacts,
    available_bytes: u64,
    gpu_offload: bool,
) -> AutoPlan {
    let budget = memory_budget(available_bytes);
    let (n_batch, n_ubatch) = batch_sizes(budget);
    let compute = compute_reserve(n_ubatch);
    let target = context_target(requested_ctx, model.n_ctx_train);
    let (kv_type, n_ctx) = choose_kv_and_ctx(model, budget, compute, target);

    let load_mode = if fits(model, budget, compute, n_ctx, kv_type) {
        ModelLoadMode::Mlock
    } else {
        ModelLoadMode::Mmap
    };

    // The actual layer count is clamped by llama.cpp; +1 includes the output
    // layer, which holds most of the vocabulary projection.
    let n_gpu_layers = if gpu_offload {
        i32::try_from(model.n_layer)
            .unwrap_or(i32::MAX)
            .saturating_add(1)
    } else {
        0
    };

    AutoPlan {
        n_ctx,
        kv_type,
        load_mode,
        n_gpu_layers,
        n_batch,
        n_ubatch,
        budget_bytes: budget,
    }
}

/// Pick mlock vs mmap before the model is loaded, when only its file size is
/// known. A model that fits comfortably is pinned; otherwise pages stay
/// reclaimable instead of risking the low-memory killer.
pub fn initial_load_mode(file_bytes: u64, available_bytes: u64) -> ModelLoadMode {
    if file_bytes.saturating_add(INITIAL_RESERVE) <= memory_budget(available_bytes) {
        ModelLoadMode::Mlock
    } else {
        ModelLoadMode::Mmap
    }
}

/// Bytes the engine may plan with, leaving headroom on top of MemAvailable.
pub fn memory_budget(available_bytes: u64) -> u64 {
    available_bytes.saturating_mul(BUDGET_NUM) / BUDGET_DEN
}

fn context_target(requested: u32, n_ctx_train: u32) -> u32 {
    let requested = requested.max(1);
    if n_ctx_train >= MIN_CTX {
        requested.min(n_ctx_train)
    } else {
        requested
    }
}

fn batch_sizes(budget: u64) -> (u32, u32) {
    let n_ubatch = if budget >= 8 * GIB {
        512
    } else if budget >= 4 * GIB {
        256
    } else {
        128
    };
    (MAX_BATCH.min(n_ubatch * 4), n_ubatch)
}

/// Conservative peak memory for the graph and logits, scaled with the
/// physical micro-batch. Values come from the 12GB-device estimate in the
/// architecture docs, rounded up.
fn compute_reserve(n_ubatch: u32) -> u64 {
    match n_ubatch {
        0..=128 => 320 * MIB,
        129..=256 => 512 * MIB,
        _ => 768 * MIB,
    }
}

fn context_fit(model: ModelFacts, budget: u64, compute: u64, kv: KvCacheType) -> u32 {
    let kv_per_token = model.kv_bytes_per_token(kv);
    if kv_per_token == 0 {
        return u32::MAX;
    }
    let free = budget
        .saturating_sub(model.weights_bytes)
        .saturating_sub(compute);
    u32::try_from(free / kv_per_token).unwrap_or(u32::MAX)
}

fn choose_kv_and_ctx(
    model: ModelFacts,
    budget: u64,
    compute: u64,
    target: u32,
) -> (KvCacheType, u32) {
    // Never trade KV precision below Q8_0: Q4_0 KV destroys attention quality
    // on models like Qwen (gibberish output). Shrink the context instead.
    let q8_fit = context_fit(model, budget, compute, KvCacheType::Q8_0);
    if q8_fit >= target {
        (KvCacheType::Q8_0, target)
    } else {
        (KvCacheType::Q8_0, q8_fit.max(MIN_CTX))
    }
}

fn fits(model: ModelFacts, budget: u64, compute: u64, n_ctx: u32, kv: KvCacheType) -> bool {
    let needed = model
        .weights_bytes
        .saturating_add(u64::from(n_ctx).saturating_mul(model.kv_bytes_per_token(kv)))
        .saturating_add(compute);
    // `budget` already keeps 30% of MemAvailable in reserve.
    needed <= budget
}

#[cfg(test)]
mod tests {
    use super::GIB;
    use super::MIB;
    use super::MIN_CTX;
    use super::ModelFacts;
    use super::initial_load_mode;
    use super::memory_budget;
    use super::plan;
    use crate::{KvCacheType, ModelLoadMode};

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

        assert_eq!(plan.kv_type, KvCacheType::Q8_0);
        assert_eq!(plan.n_ctx, MIN_CTX);
        assert_eq!(plan.load_mode, ModelLoadMode::Mmap);
        assert_eq!(plan.n_ubatch, 128);
    }

    #[test]
    fn q4_kv_is_never_planned_even_when_q8_holds_less_than_half() {
        // 7B on 7GB available: Q8 cannot hold half of 8192, but Q4 is never
        // used because it produces gibberish on sensitive models. Shrink ctx.
        let plan = plan(8192, llama_7b(), 7 * GIB, false);

        assert_eq!(plan.kv_type, KvCacheType::Q8_0);
        assert!(
            plan.n_ctx >= MIN_CTX,
            "context keeps the floor: {}",
            plan.n_ctx
        );
        assert!(
            plan.n_ctx < 8192,
            "context shrinks to fit Q8 KV: {}",
            plan.n_ctx
        );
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
    fn auto_shrink_never_drops_below_4k() {
        assert_eq!(MIN_CTX, 4096);
        // A 7B model on a tight 5GB budget cannot hold 8192 Q8 KV; the floor
        // is 4096 rather than an unusable tiny window.
        let tight = plan(8192, llama_7b(), 5 * GIB, false);
        assert_eq!(tight.n_ctx, 4096);
        // Mid-range budgets that fit e.g. 6144 tokens keep the larger size.
        for avail in [6, 7, 8] {
            let plan = plan(8192, stories_3b(), avail * GIB, false);
            assert!(plan.n_ctx >= 4096, "avail {avail} GiB -> {}", plan.n_ctx);
        }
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
}
