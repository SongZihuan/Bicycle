//! llama.cpp implementation of the worker [`Engine`].
//!
//! Runs in-process on the desktop and inside the Android `:llm` process; the
//! Android app process talks to it over AIDL through a `RemoteEngine`. All
//! llama.cpp calls happen on the runner's dedicated thread, so the raw
//! pointers in [`LlamaEngine`] never cross threads while in use.

// This crate is a thin FFI layer: helper `unsafe fn`s document their contract
// and call the generated bindings directly.
#![allow(unsafe_op_in_unsafe_fn)]

pub mod chat_template;

mod calibration;
pub mod tuning;

pub use calibration::ThreadCalibration;

use std::{
    ffi::{CStr, CString, c_char, c_void},
    path::{Path, PathBuf},
    ptr,
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use bicycle_llama_sys as sys;
use bicycle_protocol::{
    config::{KvType, LoadConfig},
    v1::{ChatMessage, FinishReason, SamplingParams},
};
use bicycle_worker_core::engine::{
    EmbedInput, EmbedStats, Engine, EngineError, EngineToken, GenStart, GenStats, GenerateInput,
};

/// Seed value telling llama.cpp to pick a random seed.
const DEFAULT_SEED: u32 = 0xFFFF_FFFF;
/// Default context when the router does not specify one.
const DEFAULT_N_CTX: u32 = 8192;
/// Upper bound for the logical batch (prompt chunks are split to fit).
const N_BATCH: u32 = 2048;
/// Physical micro-batch.
const N_UBATCH: u32 = 512;
/// GPU layer request meaning "all layers"; llama.cpp clamps it to the model.
const ALL_GPU_LAYERS: i32 = 999;
/// Shortest common prefix worth keeping: below this a full prefill is cheaper
/// than the KV bookkeeping.
const MIN_KV_REUSE_TOKENS: usize = 32;
/// Tokens kept by the repetition penalty.
const PENALTY_LAST_N: i32 = 64;

/// One-time process-wide backend initialization (llama + ggml).
static BACKEND: Once = Once::new();

pub(crate) fn backend_init() {
    BACKEND.call_once(|| {
        // SAFETY: called once per process before any other llama.cpp call.
        unsafe { sys::llama_backend_init() };
    });
}

/// Locate the GGUF file of an installed model:
/// `<models_dir>/<model_id>/*.gguf` (projection files excluded).
pub(crate) fn resolve_model_file(
    models_dir: &Path,
    model_id: &str,
) -> Result<PathBuf, EngineError> {
    if !bicycle_protocol::manifest::is_valid_id(model_id) {
        return Err(EngineError::ModelMissing(model_id.to_owned()));
    }
    let dir = models_dir.join(model_id);
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|_| EngineError::ModelMissing(model_id.to_owned()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
                && !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().contains("mmproj"))
        })
        .collect();
    candidates.sort();
    candidates
        .into_iter()
        .next()
        .ok_or_else(|| EngineError::ModelMissing(model_id.to_owned()))
}

/// KV cache element type for the context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvCacheType {
    /// Half precision: best quality, most memory.
    F16,
    /// 8-bit: the phone default, half the memory of f16.
    Q8_0,
    /// 4-bit: disabled at context creation (causes gibberish on Qwen-class models).
    Q4_0,
}

/// Clamp KV cache type to types known to preserve model output quality.
///
/// Q4_0 K/V quantization is never used for context creation (even when
/// requested explicitly or stored in older app preferences): it degrades
/// attention enough to produce gibberish on models such as Qwen2.5. Memory
/// pressure is handled by shrinking context in auto tuning instead.
pub(crate) fn normalize_kv_type(kv: KvCacheType) -> KvCacheType {
    match kv {
        KvCacheType::Q4_0 => KvCacheType::Q8_0,
        other => other,
    }
}

impl KvCacheType {
    fn to_sys(self) -> sys::ggml_type {
        match self {
            Self::F16 => sys::ggml_type_GGML_TYPE_F16,
            Self::Q8_0 => sys::ggml_type_GGML_TYPE_Q8_0,
            Self::Q4_0 => sys::ggml_type_GGML_TYPE_Q4_0,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::F16 => "f16",
            Self::Q8_0 => "q8_0",
            Self::Q4_0 => "q4_0",
        }
    }
}

/// How the model file is loaded into memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelLoadMode {
    /// Let llama.cpp decide (mmap when the platform supports it).
    Auto,
    /// Memory-map the file: fast startup, pages reclaimable by the kernel.
    Mmap,
    /// Lock the model in RAM so it is never swapped or compressed.
    Mlock,
    /// Memory-map and lock.
    MmapMlock,
}

impl ModelLoadMode {
    fn to_sys(self) -> sys::llama_load_mode {
        match self {
            Self::Auto => sys::llama_load_mode_LLAMA_LOAD_MODE_AUTO,
            Self::Mmap => sys::llama_load_mode_LLAMA_LOAD_MODE_MMAP,
            Self::Mlock => sys::llama_load_mode_LLAMA_LOAD_MODE_MLOCK,
            Self::MmapMlock => sys::llama_load_mode_LLAMA_LOAD_MODE_MMAP_MLOCK,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mmap => "mmap",
            Self::Mlock => "mlock",
            Self::MmapMlock => "mmap_mlock",
        }
    }
}

/// Number of "performance" cores on heterogeneous CPUs.
///
/// Android exposes the max frequency of every core; the fastest cluster is
/// where single-token decode should run. `None` on uniform or unknown CPUs so
/// callers can fall back to [`std::thread::available_parallelism`].
#[cfg(any(target_os = "android", target_os = "linux"))]
fn performance_cores() -> Option<usize> {
    let mut freqs = Vec::new();
    for cpu in 0.. {
        let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq");
        match std::fs::read_to_string(&path) {
            Ok(text) => freqs.push(text.trim().parse::<u64>().unwrap_or(0)),
            Err(_) => break,
        }
    }
    let max = freqs.iter().copied().max()?;
    if max == 0 || freqs.len() < 2 {
        return None;
    }
    // The big cluster runs at (close to) the top frequency.
    let fast = freqs.iter().filter(|freq| **freq * 5 >= max * 4).count();
    (fast > 0 && fast < freqs.len()).then_some(fast)
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn performance_cores() -> Option<usize> {
    None
}

/// Physical memory currently available to new work, when the platform
/// exposes it.
#[cfg(any(target_os = "android", target_os = "linux"))]
fn available_memory_bytes() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    meminfo.lines().find_map(|line| {
        let rest = line.strip_prefix("MemAvailable:")?;
        let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
        Some(kib.saturating_mul(1024))
    })
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn available_memory_bytes() -> Option<u64> {
    None
}

/// Total GGUF bytes of the directory holding `path` (split shards included).
fn model_file_bytes(path: &Path) -> u64 {
    let fallback = || std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let Some(dir) = path.parent() else {
        return fallback();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return fallback();
    };
    let total: u64 = entries
        .flatten()
        .filter(|entry| {
            let path = entry.path();
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
                && !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().contains("mmproj"))
        })
        .filter_map(|entry| entry.metadata().ok())
        .map(|meta| meta.len())
        .sum();
    if total == 0 { fallback() } else { total }
}

/// Memory-relevant metadata of a loaded model.
///
/// # Safety
/// `model` must point to a valid loaded model.
unsafe fn model_facts(model: *const sys::llama_model, file_bytes: u64) -> tuning::ModelFacts {
    let as_u32 = |value: i32| u32::try_from(value.max(0)).unwrap_or(0);
    // SAFETY: the caller guarantees a loaded model; every getter only reads
    // metadata and the pointer is not retained.
    unsafe {
        tuning::ModelFacts {
            // Some builds under-report split models; the files are the floor.
            weights_bytes: sys::llama_model_size(model).max(file_bytes),
            n_layer: as_u32(sys::llama_model_n_layer(model)),
            n_head: as_u32(sys::llama_model_n_head(model)),
            n_head_kv: as_u32(sys::llama_model_n_head_kv(model)),
            n_embd: as_u32(sys::llama_model_n_embd(model)),
            n_ctx_train: as_u32(sys::llama_model_n_ctx_train(model)),
        }
    }
}

/// Create a context with the given parameters.
///
/// # Safety
/// `model` must be a valid loaded model owned by the caller.
unsafe fn init_context(
    model: *mut sys::llama_model,
    n_ctx: u32,
    n_batch: u32,
    n_ubatch: u32,
    n_threads: i32,
    n_threads_batch: i32,
    kv_type: KvCacheType,
) -> *mut sys::llama_context {
    // SAFETY: the caller guarantees `model` is loaded; all params are plain values.
    unsafe {
        let mut params = sys::llama_context_default_params();
        params.n_ctx = n_ctx;
        params.n_batch = n_batch;
        params.n_ubatch = n_ubatch;
        params.n_threads = n_threads;
        params.n_threads_batch = n_threads_batch;
        params.type_k = kv_type.to_sys();
        params.type_v = kv_type.to_sys();
        sys::llama_init_from_model(model, params)
    }
}

/// App-side tuning applied on every model load.
///
/// The Android UI persists these choices and hands them to the `:llm`
/// process with each `load` call, so they survive app restarts.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadTuning {
    /// Derive every unset value from device memory and model metadata.
    pub auto: bool,
    /// Decode threads. `None` lets auto/calibration decide.
    pub n_threads: Option<u32>,
    /// Prompt-processing threads. `None` lets auto/calibration decide.
    pub n_threads_batch: Option<u32>,
    /// KV cache type. `None` lets auto decide.
    pub kv_type: Option<KvCacheType>,
    /// Upper bound for the requested context. `None` = no cap; still an upper
    /// bound when auto is on.
    pub n_ctx_cap: Option<u32>,
    /// Weight load mode. `None` lets auto decide.
    pub load_mode: Option<ModelLoadMode>,
    /// Layers offloaded to the GPU. `None` lets auto decide; `Some(0)` forces
    /// CPU only. Needs a GPU-enabled build.
    pub n_gpu_layers: Option<i32>,
}

/// Values actually used by the last successful load, after auto resolution.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedTuning {
    pub auto: bool,
    pub n_ctx: u32,
    pub kv_type: KvCacheType,
    pub load_mode: ModelLoadMode,
    pub n_gpu_layers: i32,
    pub n_threads: i32,
    pub n_threads_batch: i32,
    pub n_batch: u32,
    pub n_ubatch: u32,
    pub budget_bytes: u64,
}

/// llama.cpp engine backed by a model directory.
///
/// Models are resolved as `<models_dir>/<model_id>/*.gguf` (the layout the
/// worker's `ModelStore` creates after a sync).
pub struct LlamaEngine {
    models_dir: PathBuf,
    n_gpu_layers: i32,
    model: *mut sys::llama_model,
    ctx: *mut sys::llama_context,
    vocab: *const sys::llama_vocab,
    pub active: Option<String>,
    n_ctx: u32,
    /// Tokens whose KV entries are present in the context, in order.
    cached_tokens: Vec<sys::llama_token>,
    /// Session the cached KV belongs to (`None` = no valid cache).
    cached_session: Option<String>,
    /// Model the cached KV belongs to.
    cached_model: Option<String>,
    /// Last compiled Jinja chat template, keyed by its text.
    template_cache: Option<(String, crate::chat_template::ChatTemplate)>,
    /// App-side load overrides (threads, KV type, load mode, context cap).
    tuning: LoadTuning,
    /// Batch sizes actually used by the current context.
    n_batch: u32,
    n_ubatch: u32,
    /// Parameters resolved by the last successful load (for logs/status).
    pub resolved: Option<ResolvedTuning>,
    /// Dedicated embedding engine: sizes `n_ubatch` to the context window so
    /// non-causal pooling models accept long inputs beyond the 512 chat ubatch.
    embedding_only: bool,
}

// SAFETY: the engine is moved to the runner thread once and only used there;
// llama.cpp objects are not shared between threads.
unsafe impl Send for LlamaEngine {}

impl LlamaEngine {
    pub fn new(models_dir: impl Into<PathBuf>) -> Self {
        Self {
            models_dir: models_dir.into(),
            n_gpu_layers: 0,
            model: ptr::null_mut(),
            ctx: ptr::null_mut(),
            vocab: ptr::null(),
            active: None,
            n_ctx: 0,
            cached_tokens: Vec::new(),
            cached_session: None,
            cached_model: None,
            template_cache: None,
            tuning: LoadTuning::default(),
            n_batch: N_BATCH,
            n_ubatch: N_UBATCH,
            resolved: None,
            embedding_only: false,
        }
    }

    /// Overrides applied on the next model load.
    pub fn set_tuning(&mut self, tuning: LoadTuning) {
        self.tuning = tuning;
    }

    /// Offload this many layers to the GPU backend (`0` = CPU only, `<0` =
    /// auto: offload all when a GPU backend is available).
    pub fn with_gpu_layers(mut self, n_gpu_layers: i32) -> Self {
        self.n_gpu_layers = n_gpu_layers;
        self
    }

    /// Mark this engine as serving only embedding models (local PC KB node).
    pub fn with_embedding_only(mut self, enabled: bool) -> Self {
        self.embedding_only = enabled;
        self
    }

    /// Whether the linked llama.cpp has a GPU offload backend compiled in
    /// (Metal on Mac builds, Vulkan when enabled). Safe before any model load.
    pub fn gpu_offload_supported() -> bool {
        backend_init();
        // SAFETY: backend_init registered all static backends; read-only query.
        unsafe { sys::llama_supports_gpu_offload() }
    }

    /// Actual context size of the loaded model (0 when unloaded).
    pub fn n_ctx(&self) -> u32 {
        self.n_ctx
    }

    /// Parameters resolved by the last successful load as a JSON object.
    ///
    /// Empty before the first load. The Android UI shows this after each load.
    pub fn resolved_tuning_json(&self) -> String {
        let Some(resolved) = self.resolved else {
            return String::new();
        };
        serde_json::json!({
            "model_id": self.active.as_deref().unwrap_or(""),
            "auto": resolved.auto,
            "n_ctx": resolved.n_ctx,
            "kv_type": resolved.kv_type.as_str(),
            "load_mode": resolved.load_mode.as_str(),
            "n_gpu_layers": resolved.n_gpu_layers,
            "n_threads": resolved.n_threads,
            "n_threads_batch": resolved.n_threads_batch,
            "n_batch": resolved.n_batch,
            "n_ubatch": resolved.n_ubatch,
            "budget_bytes": resolved.budget_bytes,
        })
        .to_string()
    }

    /// Locate the GGUF file of an installed model.
    /// Forget the KV bookkeeping: the cache no longer matches the context.
    fn forget_cache(&mut self) {
        self.cached_tokens.clear();
        self.cached_session = None;
        self.cached_model = None;
    }

    fn resolve_model(&self, model_id: &str) -> Result<PathBuf, EngineError> {
        resolve_model_file(&self.models_dir, model_id)
    }

    /// Encode each input and extract its pooled embedding vector.
    ///
    /// llama.cpp computes mean/CLS pooling per sequence when the model
    /// declares a pooling type; unpooled (causal) models fall back to the
    /// last token's embedding. Must be called with embeddings mode enabled
    /// (see [`Engine::embed`]).
    fn embed_batch(
        &mut self,
        model_id: &str,
        inputs: &[String],
        abort: &AtomicBool,
    ) -> Result<EmbedStats, EngineError> {
        let n_embd = usize::try_from(unsafe { sys::llama_model_n_embd(self.model) })
            .map_err(|_| EngineError::Other("model reports no embedding size".into()))?;
        if n_embd == 0 {
            return Err(EngineError::Unsupported(
                "the loaded model has no embedding output",
            ));
        }
        // SAFETY: the context is loaded; pooling reflects the model metadata.
        let pooling = unsafe { sys::llama_pooling_type(self.ctx) };
        let pooled = matches!(
            pooling,
            sys::llama_pooling_type_LLAMA_POOLING_TYPE_MEAN
                | sys::llama_pooling_type_LLAMA_POOLING_TYPE_CLS
                | sys::llama_pooling_type_LLAMA_POOLING_TYPE_LAST
        );

        let mut embeddings = Vec::with_capacity(inputs.len());
        let mut prompt_tokens = 0u32;
        // One sequence (0) is enough: the context is cleared before each input,
        // and the context has n_seq_max = 1 by default.
        for (input_index, text) in inputs.iter().enumerate() {
            if abort.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            // SAFETY: the vocab outlives the call.
            let tokens = unsafe { tokenize(self.vocab, text)? };
            if tokens.is_empty() {
                return Err(EngineError::Other(format!("input {input_index} is empty")));
            }
            if tokens.len() as u32 >= self.n_ctx {
                return Err(EngineError::ContextOverflow {
                    prompt_tokens: tokens.len() as u32,
                    n_ctx: self.n_ctx,
                });
            }
            // A non-causal encode batch must fit one micro-batch; report it
            // like a context overflow instead of failing inside llama.cpp.
            if tokens.len() > self.n_ubatch as usize {
                return Err(EngineError::ContextOverflow {
                    prompt_tokens: tokens.len() as u32,
                    n_ctx: self.n_ubatch,
                });
            }
            prompt_tokens += tokens.len() as u32;

            // SAFETY: the context is loaded and this thread owns it; the
            // pointers copied out of llama.cpp are read-only and copied
            // immediately into owned vectors.
            unsafe {
                llama_clear(self.ctx);
                let batch = sys::llama_batch_ext_init(self.ctx);
                if batch.is_null() {
                    return Err(EngineError::Other("failed to allocate llama batch".into()));
                }
                let mut ok = true;
                for (i, &token) in tokens.iter().enumerate() {
                    let index = sys::llama_batch_ext_add_token(batch, 0, token);
                    if index < 0 {
                        ok = false;
                        break;
                    }
                    let pos: sys::llama_pos = i as i32;
                    if !sys::llama_batch_ext_set_pos(batch, index, &pos) {
                        ok = false;
                        break;
                    }
                }
                let rc = if ok {
                    sys::llama_process(
                        self.ctx,
                        sys::llama_process_type_LLAMA_PROCESS_TYPE_ENCODE,
                        batch,
                    )
                } else {
                    -1
                };
                sys::llama_batch_ext_free(batch);
                if rc != 0 {
                    return Err(EngineError::Other(format!(
                        "llama_encode failed for input {input_index}"
                    )));
                }

                let source = if pooled {
                    sys::llama_get_embeddings_seq(self.ctx, 0)
                } else {
                    // No pooling metadata: causal models embed via the last
                    // token.
                    sys::llama_get_embeddings_ith(self.ctx, tokens.len() as i32 - 1)
                };
                if source.is_null() {
                    return Err(EngineError::Other(format!(
                        "no embedding for input {input_index}"
                    )));
                }
                embeddings.push(std::slice::from_raw_parts(source, n_embd).to_vec());
            }
        }
        tracing::debug!(%model_id, inputs = inputs.len(), prompt_tokens, "embedded inputs");
        Ok(EmbedStats {
            embeddings,
            prompt_tokens,
        })
    }
}

impl Drop for LlamaEngine {
    fn drop(&mut self) {
        self.unload();
    }
}

impl Engine for LlamaEngine {
    fn resolved_params(&self) -> Option<bicycle_protocol::v1::InferenceParams> {
        let resolved = self.resolved?;
        Some(bicycle_protocol::v1::InferenceParams {
            n_ctx: resolved.n_ctx,
            n_threads: u32::try_from(resolved.n_threads).unwrap_or(0),
            n_threads_batch: u32::try_from(resolved.n_threads_batch).unwrap_or(0),
            kv_type: resolved.kv_type.as_str().to_owned(),
            load_mode: resolved.load_mode.as_str().to_owned(),
            n_gpu_layers: u32::try_from(resolved.n_gpu_layers).unwrap_or(0),
            n_batch: resolved.n_batch,
            n_ubatch: resolved.n_ubatch,
            auto_tune: resolved.auto,
        })
    }

    fn load(&mut self, model_id: &str, config: &LoadConfig) -> Result<(), EngineError> {
        backend_init();
        let path = self.resolve_model(model_id)?;
        self.unload();

        let file_bytes = model_file_bytes(&path);
        let available = available_memory_bytes();
        // Auto needs a memory reading; desktops without one keep the explicit
        // app-side values instead of guessing.
        let auto = self.tuning.auto && available.is_some();
        // SAFETY: the backend is initialized and this only queries its
        // compiled-in capabilities.
        let gpu_offload = unsafe { sys::llama_supports_gpu_offload() };

        let path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| EngineError::Other("model path contains NUL".into()))?;

        // A negative `with_gpu_layers` value means "auto": offload everything
        // when a GPU backend is compiled in, run on CPU otherwise.
        let engine_gpu_layers = if self.n_gpu_layers < 0 {
            if gpu_offload { ALL_GPU_LAYERS } else { 0 }
        } else {
            self.n_gpu_layers
        };
        // An explicit app value wins over auto; absent values keep the
        // engine's own defaults.
        let gpu_layers = if config.n_gpu_layers > 0 {
            i32::try_from(config.n_gpu_layers).unwrap_or(i32::MAX)
        } else if let Some(layers) = self.tuning.n_gpu_layers {
            layers
        } else if auto {
            if gpu_offload {
                // llama.cpp clamps this to the model's layer count.
                ALL_GPU_LAYERS
            } else {
                0
            }
        } else {
            engine_gpu_layers
        };
        // `Auto` means "let the engine decide", not "pin llama.cpp's auto".
        let load_mode_override = self
            .tuning
            .load_mode
            .filter(|mode| *mode != ModelLoadMode::Auto);
        let requested_load_mode = if config.use_mlock {
            ModelLoadMode::MmapMlock
        } else if config.use_mmap {
            ModelLoadMode::Mmap
        } else if let Some(mode) = load_mode_override {
            mode
        } else if auto {
            tuning::initial_load_mode(file_bytes, available.unwrap_or(0))
        } else {
            ModelLoadMode::Auto
        };

        let load_model = |mode: ModelLoadMode, layers: i32| {
            // SAFETY: params are plain values; the path outlives the call.
            unsafe {
                let mut params = sys::llama_model_default_params();
                params.n_gpu_layers = layers;
                params.load_mode = mode.to_sys();
                sys::llama_model_load_from_file(path.as_ptr(), params)
            }
        };
        let mut model = load_model(requested_load_mode, gpu_layers);
        let mut load_mode = requested_load_mode;
        if model.is_null() && matches!(load_mode, ModelLoadMode::Mlock | ModelLoadMode::MmapMlock) {
            tracing::warn!(%model_id, ?load_mode, "locked model load failed; retrying with mmap");
            load_mode = ModelLoadMode::Mmap;
            model = load_model(load_mode, gpu_layers);
        }
        if model.is_null() {
            return Err(EngineError::ModelMissing(model_id.to_owned()));
        }

        // SAFETY: `model` is a valid, owned pointer.
        let mut vocab = unsafe { sys::llama_model_get_vocab(model) };
        let facts = unsafe { model_facts(model, file_bytes) };
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        // Decode is memory-bound: keep it on the fast cluster on big.LITTLE
        // phones. Prompt processing is compute-bound and uses every core.
        let threads = if config.n_threads > 0 {
            config.n_threads as i32
        } else if let Some(threads) = self.tuning.n_threads.filter(|threads| *threads > 0) {
            threads as i32
        } else {
            performance_cores()
                .unwrap_or(cores.saturating_sub(1).max(1))
                .max(1) as i32
        };
        let threads_batch = self
            .tuning
            .n_threads_batch
            .filter(|threads| *threads > 0)
            .map_or_else(
                || cores.saturating_sub(1).max(1) as i32,
                |threads| threads as i32,
            );

        let requested_ctx = if config.n_ctx == 0 {
            DEFAULT_N_CTX
        } else {
            config.n_ctx
        };
        // Respect the model's training context window even when memory auto
        // tuning is off: running past n_ctx_train degrades attention quality.
        let train_cap = if facts.n_ctx_train >= tuning::MIN_CTX {
            facts.n_ctx_train
        } else {
            u32::MAX
        };
        let requested_ctx = requested_ctx.min(train_cap);
        let auto_plan =
            auto.then(|| tuning::plan(requested_ctx, facts, available.unwrap_or(0), gpu_offload));
        let ctx_cap = self.tuning.n_ctx_cap.filter(|cap| *cap > 0);
        let n_ctx = match (auto_plan, ctx_cap) {
            // A user cap is an upper bound, never a reason to exceed the plan.
            (Some(plan), Some(cap)) => plan.n_ctx.min(cap),
            (Some(plan), None) => plan.n_ctx,
            (None, Some(cap)) => requested_ctx.min(cap),
            (None, None) => requested_ctx,
        }
        .min(train_cap);
        let kv_type = match config.kv_type {
            KvType::Unspecified => self
                .tuning
                .kv_type
                .or(auto_plan.map(|plan| plan.kv_type))
                .unwrap_or(KvCacheType::Q8_0),
            KvType::F16 => KvCacheType::F16,
            KvType::Q8_0 => KvCacheType::Q8_0,
            KvType::Q4_0 => KvCacheType::Q4_0,
        };
        let kv_type = {
            let normalized = normalize_kv_type(kv_type);
            if normalized != kv_type {
                tracing::warn!(%model_id, "q4_0 KV cache is unsupported; using q8_0 instead");
            }
            normalized
        };
        let (mut n_batch, mut n_ubatch) =
            auto_plan.map_or((N_BATCH, N_UBATCH), |plan| (plan.n_batch, plan.n_ubatch));
        if self.embedding_only {
            // llama.cpp requires n_ubatch >= n_tokens for non-causal attention
            // (used by pooling embedding models). Sizing ubatch to the context
            // window prevents 500-800 char CJK chunks from failing ContextOverflow.
            n_ubatch = n_ctx.clamp(64, 4096).min(n_ctx);
            n_batch = n_batch.max(n_ubatch);
        }
        let max_gpu_layers = i32::try_from(facts.n_layer.saturating_add(1)).unwrap_or(i32::MAX);
        let mut applied_gpu_layers =
            if self.tuning.n_gpu_layers.is_some() || config.n_gpu_layers > 0 {
                gpu_layers
            } else {
                auto_plan.map_or(gpu_layers, |plan| plan.n_gpu_layers)
            };
        if applied_gpu_layers > max_gpu_layers {
            applied_gpu_layers = max_gpu_layers;
        }

        // SAFETY: `model` is loaded and owned here; params are plain values.
        let mut ctx = unsafe {
            init_context(
                model,
                n_ctx,
                n_batch,
                n_ubatch,
                threads,
                threads_batch,
                kv_type,
            )
        };
        let mut effective_kv = kv_type;
        if ctx.is_null() && kv_type != KvCacheType::F16 {
            // Some models (head size not a multiple of the block) cannot use
            // quantized KV; retry with the f16 default.
            tracing::warn!(%model_id, "quantized KV unsupported; retrying with f16");
            ctx = unsafe {
                init_context(
                    model,
                    n_ctx,
                    n_batch,
                    n_ubatch,
                    threads,
                    threads_batch,
                    KvCacheType::F16,
                )
            };
            if !ctx.is_null() {
                effective_kv = KvCacheType::F16;
            }
        }
        if ctx.is_null() && applied_gpu_layers > 0 {
            tracing::warn!(
                %model_id,
                "GPU context allocation failed; reloading the model on CPU"
            );
            // SAFETY: no context was created from this model, and the engine
            // holds no other reference to it.
            unsafe { sys::llama_model_free(model) };
            applied_gpu_layers = 0;
            model = load_model(load_mode, 0);
            if model.is_null() {
                return Err(EngineError::ModelMissing(model_id.to_owned()));
            }
            // SAFETY: `model` is valid and owned here.
            vocab = unsafe { sys::llama_model_get_vocab(model) };
            ctx = unsafe {
                init_context(
                    model,
                    n_ctx,
                    n_batch,
                    n_ubatch,
                    threads,
                    threads_batch,
                    effective_kv,
                )
            };
        }
        // Never fall back to Q4_0 KV here: Q4_0 cache causes gibberish on
        // models such as Qwen (see normalize_kv_type). Keep Q8_0 (or the F16
        // fallback above) and halve the context instead.
        let retry_floor = requested_ctx.min(tuning::MIN_CTX);
        let mut retry_ctx = n_ctx;
        while ctx.is_null() && retry_ctx > retry_floor {
            retry_ctx = (retry_ctx / 2).max(retry_floor);
            tracing::warn!(
                %model_id,
                n_ctx = retry_ctx,
                kv = ?effective_kv,
                "context allocation failed; retrying with smaller context"
            );
            ctx = unsafe {
                init_context(
                    model,
                    retry_ctx,
                    n_batch,
                    n_ubatch,
                    threads,
                    threads_batch,
                    effective_kv,
                )
            };
        }
        if ctx.is_null() {
            // SAFETY: `model` is still owned here.
            unsafe { sys::llama_model_free(model) };
            return Err(EngineError::Other("failed to create llama context".into()));
        }

        self.model = model;
        self.ctx = ctx;
        self.vocab = vocab;
        self.active = Some(model_id.to_owned());
        self.n_batch = n_batch;
        self.n_ubatch = n_ubatch;
        // SAFETY: `ctx` is valid.
        self.n_ctx = unsafe { sys::llama_n_ctx(ctx) };
        let resolved = ResolvedTuning {
            auto,
            n_ctx: self.n_ctx,
            kv_type: effective_kv,
            load_mode,
            n_gpu_layers: applied_gpu_layers,
            n_threads: threads,
            n_threads_batch: threads_batch,
            n_batch,
            n_ubatch,
            budget_bytes: auto_plan.map_or(0, |plan| plan.budget_bytes),
        };
        self.resolved = Some(resolved);
        tracing::info!(
            %model_id,
            auto = resolved.auto,
            n_ctx = resolved.n_ctx,
            kv = ?resolved.kv_type,
            load_mode = ?resolved.load_mode,
            gpu_layers = resolved.n_gpu_layers,
            threads = resolved.n_threads,
            threads_batch = resolved.n_threads_batch,
            n_batch = resolved.n_batch,
            n_ubatch = resolved.n_ubatch,
            weights_mb = facts.weights_bytes / (1024 * 1024),
            available_mb = available.unwrap_or(0) / (1024 * 1024),
            budget_mb = auto_plan.map_or(0, |plan| plan.budget_bytes / (1024 * 1024)),
            "llama model loaded"
        );
        Ok(())
    }

    fn unload(&mut self) {
        // SAFETY: pointers are either null or owned by this engine, and are
        // freed exactly once (they are nulled afterwards).
        unsafe {
            if !self.ctx.is_null() {
                sys::llama_free(self.ctx);
                self.ctx = ptr::null_mut();
            }
            if !self.model.is_null() {
                sys::llama_model_free(self.model);
                self.model = ptr::null_mut();
            }
        }
        self.vocab = ptr::null();
        self.active = None;
        self.n_ctx = 0;
        self.n_batch = N_BATCH;
        self.n_ubatch = N_UBATCH;
        self.resolved = None;
        self.forget_cache();
    }

    fn warmup(&mut self) -> Result<(), EngineError> {
        if self.ctx.is_null() {
            return Err(EngineError::NotLoaded);
        }
        // A one-token decode forces graph allocation before the first real
        // request, then the KV is cleared again.
        // SAFETY: the context is loaded and this thread owns it.
        unsafe {
            let token = sys::llama_vocab_bos(self.vocab);
            let token = if token < 0 { 0 } else { token };
            let result = process_tokens(self.ctx, &[token], 0, true);
            llama_clear(self.ctx);
            self.forget_cache();
            result
        }
    }

    fn generate(
        &mut self,
        input: GenerateInput<'_>,
        abort: &AtomicBool,
        on_start: &mut dyn FnMut(GenStart),
        on_token: &mut dyn FnMut(EngineToken) -> bool,
    ) -> Result<GenStats, EngineError> {
        if self.ctx.is_null() || self.vocab.is_null() {
            return Err(EngineError::NotLoaded);
        }
        if self.active.as_deref() != Some(input.model_id) {
            return Err(EngineError::ModelMissing(input.model_id.to_owned()));
        }

        // SAFETY: the context and vocab are loaded and only used on this thread.
        let prompt_text = unsafe {
            render_prompt(
                self.model,
                input.messages,
                input.chat_template,
                &mut self.template_cache,
            )?
        };
        // SAFETY: same as above.
        let tokens = unsafe { tokenize(self.vocab, &prompt_text)? };
        if tokens.is_empty() {
            return Err(EngineError::Other("empty prompt".into()));
        }
        if tokens.len() as u32 >= self.n_ctx {
            return Err(EngineError::ContextOverflow {
                prompt_tokens: tokens.len() as u32,
                n_ctx: self.n_ctx,
            });
        }

        // Longest prefix already in the KV cache, but only for the same
        // session and model: the KV slot is shared, and reusing another
        // session's prefix would thrash it.
        let same_context = self.cached_session.as_deref() == Some(input.session_id)
            && self.cached_model.as_deref() == Some(input.model_id);
        let mut reuse = if same_context {
            reusable_prefix(&tokens, &self.cached_tokens)
        } else {
            0
        };
        if reuse < MIN_KV_REUSE_TOKENS {
            reuse = 0;
        }

        if reuse == 0 {
            // SAFETY: this engine owns the context.
            unsafe { llama_clear(self.ctx) };
            self.forget_cache();
        } else {
            // SAFETY: the context is loaded and owned by this engine.
            let truncated = unsafe {
                let memory = sys::llama_get_memory(self.ctx);
                !memory.is_null() && sys::llama_memory_seq_rm(memory, 0, reuse as i32, -1)
            };
            if truncated {
                self.cached_tokens.truncate(reuse);
            } else {
                // Some caches cannot drop a suffix; start over.
                unsafe { llama_clear(self.ctx) };
                self.forget_cache();
                reuse = 0;
            }
        }
        // The KV now belongs to this prompt, whatever happens next.
        self.cached_session = Some(input.session_id.to_owned());
        self.cached_model = Some(input.model_id.to_owned());
        on_start(GenStart {
            prompt_tokens: tokens.len() as u32,
            reused_tokens: reuse as u32,
        });

        let _abort = AbortGuard::install(self.ctx, abort);
        let grammar = match input.grammar {
            Some(grammar) => Some(
                CString::new(grammar)
                    .map_err(|_| EngineError::Other("grammar contains NUL".into()))?,
            ),
            None => None,
        };
        // SAFETY: sampler chain only references the loaded vocab and grammar.
        let sampler = unsafe { build_sampler(self.vocab, input.sampling, grammar.as_deref()) }?;

        let start = Instant::now();
        let n_batch = (self.n_batch as usize).max(1);
        let mut processed = reuse;
        while processed < tokens.len() {
            let end = (processed + n_batch).min(tokens.len());
            // SAFETY: chunk bounds are valid; logits requested on the last one.
            let result = unsafe {
                process_tokens(
                    self.ctx,
                    &tokens[processed..end],
                    processed as i32,
                    end == tokens.len(),
                )
            };
            if let Err(err) = result {
                // The cache may hold a partial chunk; never reuse it.
                self.forget_cache();
                return Err(err);
            }
            self.cached_tokens
                .extend_from_slice(&tokens[processed..end]);
            processed = end;
        }

        let max_tokens = if input.sampling.max_tokens == 0 {
            u32::MAX
        } else {
            input.sampling.max_tokens
        };
        let mut n_past = tokens.len() as i32;
        let mut generated = 0u32;
        let mut ttft_ms = None;
        let mut utf8 = Utf8Buffer::default();
        let finish_reason;

        loop {
            if abort.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            if generated >= max_tokens {
                finish_reason = FinishReason::Length;
                break;
            }
            if n_past as u32 >= self.n_ctx {
                finish_reason = FinishReason::Length;
                break;
            }

            // SAFETY: sampler and context are valid for this generation.
            let token = unsafe { sys::llama_sampler_sample(sampler.0, self.ctx, -1) };
            if token < 0 {
                return Err(EngineError::Other("sampling returned no token".into()));
            }
            // SAFETY: vocab is valid while the model is loaded.
            if unsafe { sys::llama_vocab_is_eog(self.vocab, token) } {
                finish_reason = FinishReason::Stop;
                break;
            }

            // SAFETY: vocab is valid while the model is loaded.
            let text = utf8.push(&unsafe { token_bytes(self.vocab, token) });
            if !text.is_empty() {
                ttft_ms.get_or_insert_with(|| start.elapsed().as_secs_f64() * 1000.0);
                generated += 1;
                if !on_token(EngineToken {
                    token_id: token as u32,
                    text,
                }) {
                    return Err(EngineError::Cancelled);
                }
            }

            // SAFETY: decoding one token at the next position. A failed decode
            // leaves the token out of `cached_tokens`, so the next request
            // truncates the KV at the cached prefix.
            unsafe { process_tokens(self.ctx, &[token], n_past, true)? };
            self.cached_tokens.push(token);
            n_past += 1;
        }

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(GenStats {
            prompt_tokens: tokens.len() as u32,
            completion_tokens: generated,
            ttft_ms: ttft_ms.unwrap_or(0.0),
            decode_ms: elapsed_ms,
            finish_reason,
        })
    }

    fn embed(
        &mut self,
        input: EmbedInput<'_>,
        abort: &AtomicBool,
    ) -> Result<EmbedStats, EngineError> {
        let EmbedInput { model_id, inputs } = input;
        if self.ctx.is_null() || self.vocab.is_null() {
            return Err(EngineError::NotLoaded);
        }
        if self.active.as_deref() != Some(model_id) {
            return Err(EngineError::ModelMissing(model_id.to_owned()));
        }
        if inputs.is_empty() {
            return Err(EngineError::Other("no inputs to embed".into()));
        }

        // SAFETY: the context/model are loaded and owned by this thread. All
        // embedding state is reset before returning so generation keeps
        // working with the same context.
        unsafe {
            sys::llama_set_embeddings(self.ctx, true);
            sys::llama_set_causal_attn(self.ctx, false);
        }
        let result = self.embed_batch(model_id, inputs, abort);

        // SAFETY: same context; restores generation mode and clears the KV
        // used by the embedding encodes.
        unsafe {
            sys::llama_set_embeddings(self.ctx, false);
            sys::llama_set_causal_attn(self.ctx, true);
            llama_clear(self.ctx);
        }
        self.forget_cache();

        result
    }

    fn supports_embed(&self) -> bool {
        true
    }

    fn active_model(&self) -> Option<&str> {
        self.active.as_deref()
    }
}

// ============================================================================
// llama.cpp helpers
// ============================================================================

/// Longest prefix of `prompt` already present in `cached`.
///
/// Leaves at least one token to decode: the sampler needs logits from the
/// last prompt token, which only a forward pass produces.
pub fn reusable_prefix(prompt: &[sys::llama_token], cached: &[sys::llama_token]) -> usize {
    let mut reuse = 0usize;
    while reuse < prompt.len() && reuse < cached.len() && prompt[reuse] == cached[reuse] {
        reuse += 1;
    }
    if reuse == prompt.len() {
        reuse = reuse.saturating_sub(1);
    }
    reuse
}

/// Clear the KV cache of a context.
///
/// # Safety
/// `ctx` must be a valid context owned by the caller.
pub unsafe fn llama_clear(ctx: *mut sys::llama_context) {
    let memory = sys::llama_get_memory(ctx);
    if !memory.is_null() {
        sys::llama_memory_clear(memory, true);
    }
}

/// Process `tokens` starting at `start_pos`, optionally producing logits for
/// the last token.
///
/// # Safety
/// `ctx` must be a valid context owned by the caller.
pub unsafe fn process_tokens(
    ctx: *mut sys::llama_context,
    tokens: &[sys::llama_token],
    start_pos: i32,
    want_logits: bool,
) -> Result<(), EngineError> {
    let batch = sys::llama_batch_ext_init(ctx);
    if batch.is_null() {
        return Err(EngineError::Other("failed to allocate llama batch".into()));
    }
    let last = tokens.len().saturating_sub(1);
    for (i, &token) in tokens.iter().enumerate() {
        let index = sys::llama_batch_ext_add_token(batch, 0, token);
        if index < 0 {
            sys::llama_batch_ext_free(batch);
            return Err(EngineError::Other(format!("invalid batch token: {index}")));
        }
        let pos: sys::llama_pos = start_pos + i as i32;
        sys::llama_batch_ext_set_pos(batch, index, &pos);
        if want_logits && i == last {
            sys::llama_batch_ext_set_output_logits(batch, index, true);
        }
    }
    let rc = sys::llama_process(
        ctx,
        sys::llama_process_type_LLAMA_PROCESS_TYPE_DECODE,
        batch,
    );
    sys::llama_batch_ext_free(batch);
    match rc {
        0 => Ok(()),
        // 1: no KV slot, 2: aborted, -1: invalid batch, < -1: fatal.
        2 => Err(EngineError::Cancelled),
        _ => Err(EngineError::Other(format!("llama_process failed: {rc}"))),
    }
}

/// Render the chat prompt with the protocol template, the model template or a
/// plain fallback.
///
/// Order: Jinja via [`crate::chat_template`] (full HF templates), then
/// llama.cpp's fixed template list, then a plain `role: content` prompt.
///
/// # Safety
/// `model` must be a valid loaded model.
pub(crate) unsafe fn render_prompt(
    model: *mut sys::llama_model,
    messages: &[ChatMessage],
    template_override: Option<&str>,
    cache: &mut Option<(String, crate::chat_template::ChatTemplate)>,
) -> Result<String, EngineError> {
    let model_template = sys::llama_model_chat_template(model, ptr::null());
    let model_template = if model_template.is_null() {
        None
    } else {
        CStr::from_ptr(model_template).to_str().ok()
    };
    let Some(template) = template_override.or(model_template) else {
        return Ok(fallback_prompt(messages));
    };

    // Preferred path: a real Jinja engine in Rust.
    let vocab = sys::llama_model_get_vocab(model);
    let bos = vocab_token_text(vocab, sys::llama_vocab_bos(vocab));
    let eos = vocab_token_text(vocab, sys::llama_vocab_eos(vocab));
    match cached_template(cache, template)
        .and_then(|template| template.render(messages, &bos, &eos))
    {
        Ok(prompt) => return Ok(prompt),
        Err(err) => {
            tracing::debug!(%err, "jinja chat template failed; trying llama.cpp's template list")
        }
    }

    // Fallback: llama.cpp's built-in template list (exact match only).
    let template = CString::new(template)
        .map_err(|_| EngineError::Other("chat template contains NUL".into()))?;

    let roles: Vec<CString> = messages
        .iter()
        .map(|m| {
            CString::new(m.role.as_bytes())
                .map_err(|_| EngineError::Other("message role contains NUL".into()))
        })
        .collect::<Result<_, _>>()?;
    let contents: Vec<CString> = messages
        .iter()
        .map(|m| {
            CString::new(m.content.as_bytes())
                .map_err(|_| EngineError::Other("message content contains NUL".into()))
        })
        .collect::<Result<_, _>>()?;
    let chat: Vec<sys::llama_chat_message> = roles
        .iter()
        .zip(&contents)
        .map(|(role, content)| sys::llama_chat_message {
            role: role.as_ptr(),
            content: content.as_ptr(),
        })
        .collect();

    let needed = sys::llama_chat_apply_template(
        template.as_ptr(),
        chat.as_ptr(),
        chat.len(),
        true,
        ptr::null_mut(),
        0,
    );
    if needed <= 0 {
        tracing::warn!("chat template failed; using plain prompt");
        return Ok(fallback_prompt(messages));
    }
    let mut buf = vec![0u8; needed as usize];
    let written = sys::llama_chat_apply_template(
        template.as_ptr(),
        chat.as_ptr(),
        chat.len(),
        true,
        buf.as_mut_ptr() as *mut c_char,
        buf.len() as i32,
    );
    if written < 0 {
        return Ok(fallback_prompt(messages));
    }
    buf.truncate(written as usize);
    String::from_utf8(buf)
        .map_err(|_| EngineError::Other("chat template produced invalid UTF-8".into()))
}

/// Compile `template` once and reuse it while the text stays the same.
pub fn cached_template<'a>(
    cache: &'a mut Option<(String, crate::chat_template::ChatTemplate)>,
    template: &str,
) -> Result<&'a crate::chat_template::ChatTemplate, crate::chat_template::TemplateError> {
    let hit = cache.as_ref().is_some_and(|(text, _)| text == template);
    if !hit {
        *cache = Some((
            template.to_owned(),
            crate::chat_template::ChatTemplate::new(template)?,
        ));
    }
    Ok(&cache.as_ref().expect("filled above").1)
}

/// Minimal `role: content` prompt for models without a chat template.
fn fallback_prompt(messages: &[ChatMessage]) -> String {
    let mut out = String::new();
    for message in messages {
        out.push_str(&message.role);
        out.push_str(": ");
        out.push_str(&message.content);
        out.push('\n');
    }
    out.push_str("assistant: ");
    out
}

/// Text of a special token (`<s>`, `</s>`), exposed to chat templates as
/// `bos_token` / `eos_token`.
///
/// # Safety
/// `vocab` must belong to a loaded model.
pub(crate) unsafe fn vocab_token_text(
    vocab: *const sys::llama_vocab,
    token: sys::llama_token,
) -> String {
    if token < 0 {
        return String::new();
    }
    let text = sys::llama_vocab_get_text(vocab, token);
    if text.is_null() {
        String::new()
    } else {
        CStr::from_ptr(text).to_string_lossy().into_owned()
    }
}

/// Tokenize `text` (special tokens parsed, BOS added when the model wants it).
///
/// # Safety
/// `vocab` must belong to a loaded model.
pub(crate) unsafe fn tokenize(
    vocab: *const sys::llama_vocab,
    text: &str,
) -> Result<Vec<sys::llama_token>, EngineError> {
    let bytes = text.as_bytes();
    let len =
        i32::try_from(bytes.len()).map_err(|_| EngineError::Other("prompt is too long".into()))?;
    let needed = sys::llama_tokenize(
        vocab,
        bytes.as_ptr() as *const c_char,
        len,
        ptr::null_mut(),
        0,
        true,
        true,
    );
    if needed == i32::MIN {
        return Err(EngineError::Other("tokenization overflow".into()));
    }
    let count = if needed < 0 { -needed } else { needed };
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut tokens = vec![0; count as usize];
    let written = sys::llama_tokenize(
        vocab,
        bytes.as_ptr() as *const c_char,
        len,
        tokens.as_mut_ptr(),
        count,
        true,
        true,
    );
    if written < 0 {
        return Err(EngineError::Other("tokenization failed".into()));
    }
    tokens.truncate(written as usize);
    Ok(tokens)
}

/// Raw bytes of one token's text piece.
///
/// # Safety
/// `vocab` must belong to a loaded model.
pub(crate) unsafe fn token_bytes(
    vocab: *const sys::llama_vocab,
    token: sys::llama_token,
) -> Vec<u8> {
    let mut buf = [0u8; 128];
    let written = sys::llama_token_to_piece(
        vocab,
        token,
        buf.as_mut_ptr() as *mut c_char,
        buf.len() as i32,
        0,
        false,
    );
    if written < 0 {
        let mut big = vec![0u8; (-written) as usize];
        let written = sys::llama_token_to_piece(
            vocab,
            token,
            big.as_mut_ptr() as *mut c_char,
            big.len() as i32,
            0,
            false,
        );
        if written < 0 {
            return Vec::new();
        }
        big.truncate(written as usize);
        big
    } else {
        buf[..written as usize].to_vec()
    }
}

/// Sampler chain for one generation, freed on drop.
pub(crate) struct Sampler(*mut sys::llama_sampler);

impl Drop for Sampler {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the chain owns every sampler added to it.
            unsafe { sys::llama_sampler_free(self.0) };
        }
    }
}

/// Build the sampling chain: grammar -> penalties -> top_k -> top_p -> temp
/// -> distribution.
///
/// Grammar must run before top_k/top_p/temp (matching llama.cpp `common_sampler`).
/// If top_k/top_p run first, the few surviving tokens may all be rejected by the
/// grammar, leaving every logit at `-INFINITY`; `dist` then samples an arbitrary
/// grammar-invalid token from NaN probabilities and `llama_grammar_accept_token`
/// throws an uncaught C++ exception across the FFI boundary (aborting the process).
///
/// # Safety
/// `vocab` must belong to a loaded model and `grammar` must outlive the chain.
pub(crate) unsafe fn build_sampler(
    vocab: *const sys::llama_vocab,
    sampling: &SamplingParams,
    grammar: Option<&CStr>,
) -> Result<Sampler, EngineError> {
    let mut params = sys::llama_sampler_chain_default_params();
    params.no_perf = true;
    let chain = sys::llama_sampler_chain_init(params);
    if chain.is_null() {
        return Err(EngineError::Other("failed to create sampler chain".into()));
    }
    let sampler = Sampler(chain);

    if let Some(grammar) = grammar {
        let root = c"root";
        let grammar_sampler =
            sys::llama_sampler_init_grammar(vocab, grammar.as_ptr(), root.as_ptr());
        if grammar_sampler.is_null() {
            // A null sampler in the chain dereferences on the first sample
            // (llama.cpp has no null check); drop the chain and report a
            // client error instead of crashing the process.
            return Err(EngineError::InvalidGrammar);
        }
        sys::llama_sampler_chain_add(chain, grammar_sampler);
    }
    let n_vocab = sys::llama_vocab_n_tokens(vocab);
    if sampling.repeat_penalty > 0.0 && sampling.repeat_penalty != 1.0 {
        sys::llama_sampler_chain_add(
            chain,
            sys::llama_sampler_init_penalties(
                n_vocab,
                PENALTY_LAST_N,
                sampling.repeat_penalty,
                0.0,
                0.0,
            ),
        );
    }
    if sampling.top_k > 0 {
        sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_top_k(sampling.top_k as i32));
    }
    if sampling.top_p > 0.0 && sampling.top_p <= 1.0 {
        sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_top_p(sampling.top_p, 1));
    }
    sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_temp(sampling.temperature));
    let seed = if sampling.seed == 0 {
        DEFAULT_SEED
    } else {
        sampling.seed as u32
    };
    sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_dist(seed));
    Ok(sampler)
}

/// Installs the abort callback for one generation and resets it on drop.
struct AbortGuard {
    ctx: *mut sys::llama_context,
}

impl AbortGuard {
    fn install(ctx: *mut sys::llama_context, abort: &AtomicBool) -> Self {
        let data = (abort as *const AtomicBool).cast_mut().cast::<c_void>();
        // SAFETY: `abort` outlives the guard (it is borrowed by generate).
        unsafe { sys::llama_set_abort_callback(ctx, Some(abort_callback), data) };
        Self { ctx }
    }
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        // SAFETY: the context is still alive (owned by the engine).
        unsafe { sys::llama_set_abort_callback(self.ctx, None, ptr::null_mut()) };
    }
}

/// llama.cpp abort hook: returning true interrupts the current computation.
extern "C" fn abort_callback(data: *mut c_void) -> bool {
    if data.is_null() {
        return false;
    }
    // SAFETY: `AbortGuard` passes a pointer to a live `AtomicBool`.
    let abort = unsafe { &*data.cast::<AtomicBool>() };
    abort.load(Ordering::Relaxed)
}

/// Buffers token bytes so that only complete UTF-8 text reaches the stream.
#[derive(Default)]
pub struct Utf8Buffer {
    pending: Vec<u8>,
}

impl Utf8Buffer {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    out.push_str(text);
                    self.pending.clear();
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if valid > 0 {
                        // SAFETY: `valid_up_to` bytes are valid UTF-8.
                        out.push_str(unsafe {
                            std::str::from_utf8_unchecked(&self.pending[..valid])
                        });
                        self.pending.drain(..valid);
                    }
                    if err.error_len().is_some() {
                        // Invalid byte: skip it and resynchronize.
                        self.pending.remove(0);
                        continue;
                    }
                    break;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use crate::{Utf8Buffer, reusable_prefix};

    use super::*;

    #[test]
    fn q4_kv_is_normalized_to_q8() {
        assert_eq!(normalize_kv_type(KvCacheType::Q4_0), KvCacheType::Q8_0);
        assert_eq!(normalize_kv_type(KvCacheType::Q8_0), KvCacheType::Q8_0);
        assert_eq!(normalize_kv_type(KvCacheType::F16), KvCacheType::F16);
    }

    #[test]
    fn utf8_buffer_joins_split_sequences() {
        let mut buffer = Utf8Buffer::default();
        // "你" = E4 BD A0, split across three tokens.
        assert_eq!(buffer.push(&[0xE4]), "");
        assert_eq!(buffer.push(&[0xBD]), "");
        assert_eq!(buffer.push(&[0xA0]), "你");
        assert_eq!(buffer.push(b" ok"), " ok");
    }

    #[test]
    fn utf8_buffer_skips_invalid_bytes() {
        let mut buffer = Utf8Buffer::default();
        assert_eq!(buffer.push(&[0xFF, b'a']), "a");
    }

    #[test]
    fn chat_templates_are_cached_by_text() {
        let mut cache = None;
        cached_template(&mut cache, "{{ bos_token }}").unwrap();
        assert_eq!(cache.as_ref().unwrap().0, "{{ bos_token }}");
        cached_template(&mut cache, "{{ eos_token }}").unwrap();
        assert_eq!(cache.as_ref().unwrap().0, "{{ eos_token }}");
        // A template that does not compile never replaces the good one.
        assert!(cached_template(&mut cache, "{% for %}").is_err());
        assert_eq!(cache.as_ref().unwrap().0, "{{ eos_token }}");
    }

    #[test]
    fn resolved_tuning_is_reported_as_json() {
        let mut engine = LlamaEngine::new("/nonexistent");
        engine.active = Some("test-model".into());
        engine.resolved = Some(ResolvedTuning {
            auto: true,
            n_ctx: 4096,
            kv_type: KvCacheType::Q4_0,
            load_mode: ModelLoadMode::Mlock,
            n_gpu_layers: 0,
            n_threads: 4,
            n_threads_batch: 7,
            n_batch: 1024,
            n_ubatch: 256,
            budget_bytes: 6 * 1024 * 1024 * 1024,
        });

        let json: serde_json::Value =
            serde_json::from_str(&engine.resolved_tuning_json()).expect("valid JSON");
        assert_eq!(json["model_id"], "test-model");
        assert_eq!(json["auto"], true);
        assert_eq!(json["n_ctx"], 4096);
        assert_eq!(json["kv_type"], "q4_0");
        assert_eq!(json["load_mode"], "mlock");
        assert_eq!(json["n_threads"], 4);
        assert_eq!(json["n_threads_batch"], 7);
        assert_eq!(json["n_batch"], 1024);
        assert_eq!(json["n_ubatch"], 256);
        assert_eq!(json["budget_bytes"], 6u64 * 1024 * 1024 * 1024);
    }

    #[test]
    fn resolved_tuning_is_empty_before_load() {
        let engine = LlamaEngine::new("/nonexistent");
        assert!(engine.resolved_tuning_json().is_empty());
    }

    #[test]
    fn reusable_prefix_keeps_one_token_to_decode() {
        assert_eq!(reusable_prefix(&[1, 2, 3], &[]), 0, "cold cache");
        assert_eq!(reusable_prefix(&[1, 2, 3], &[1, 2]), 2, "cache is a prefix");
        assert_eq!(
            reusable_prefix(&[1, 9], &[1, 2, 3]),
            1,
            "stops at a mismatch"
        );
        assert_eq!(
            reusable_prefix(&[1, 2, 3], &[1, 2, 3, 4]),
            2,
            "full match still decodes the last token"
        );
        assert_eq!(reusable_prefix(&[7], &[7]), 0, "single token");
    }
}
