//! Shared helpers for HTTP / worker integration tests.

#![allow(dead_code)]

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bicycle_protocol::{
    config::LoadConfig,
    manifest::{ModelManifest, ModelSource, SourceKind},
};
use bicycle_worker_core::engine::{
    EmbedInput, EmbedStats, Engine, EngineError, EngineToken, GenStart, GenStats, GenerateInput,
    MockEngine,
};

pub fn temp_dir(tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    // macOS `SystemTime::now()` has microsecond granularity: parallel tests can
    // otherwise receive identical timestamps and race on `pairing.json.tmp`.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-{tag}-{}-{nanos}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Poll a condition for up to 3 s, panicking if it never holds.
pub async fn wait_for(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within 3s");
}

/// Write a minimal local mock GGUF file plus a valid manifest into `repo_root`.
pub fn install_repo_model(repo_root: &Path, model: &str) {
    install_repo_model_with_type(
        repo_root,
        model,
        bicycle_protocol::manifest::ModelType::Chat,
    );
}

/// Same as [`install_repo_model`], with an explicit `model_type` (`chat` or `embedding`).
pub fn install_repo_model_with_type(
    repo_root: &Path,
    model: &str,
    model_type: bicycle_protocol::manifest::ModelType,
) {
    let dir = repo_root.join("models").join(model);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mock.gguf"), b"GGUF").unwrap();
    let manifest = ModelManifest {
        id: model.into(),
        display_name: model.into(),
        model_type,
        family: None,
        params_b: None,
        quant: None,
        file: "mock.gguf".into(),
        size_bytes: 4,
        sha256: "0".repeat(64),
        n_ctx_max: 4096,
        n_ctx_default: None,
        chat_template: None,
        mmproj: None,
        min_ram_mb: None,
        min_free_disk_mb: None,
        llama_cpp_min_build: None,
        license: None,
        logo: None,
        sources: vec![ModelSource {
            kind: SourceKind::Local,
            url: "local".into(),
            priority: 0,
        }],
    };
    manifest.validate().unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
}

/// Engine that replays one scripted reply per generation (repeating the last
/// one once exhausted), delegating loads/embeddings to `MockEngine` and
/// recording every prompt it saw.
pub struct ScriptedEngine {
    replies: VecDeque<String>,
    fallback: String,
    prompts: Arc<StdMutex<Vec<String>>>,
    inner: MockEngine,
}

impl ScriptedEngine {
    pub fn new(replies: &[&str]) -> Self {
        let fallback = replies.last().copied().unwrap_or("plain answer").to_owned();
        Self {
            replies: replies.iter().map(|reply| (*reply).to_owned()).collect(),
            fallback,
            prompts: Arc::new(StdMutex::new(Vec::new())),
            inner: MockEngine::default(),
        }
    }

    pub fn prompts(&self) -> Arc<StdMutex<Vec<String>>> {
        self.prompts.clone()
    }
}

impl Engine for ScriptedEngine {
    fn load(&mut self, model_id: &str, config: &LoadConfig) -> Result<(), EngineError> {
        self.inner.load(model_id, config)
    }

    fn unload(&mut self) {
        self.inner.unload();
    }

    fn warmup(&mut self) -> Result<(), EngineError> {
        self.inner.warmup()
    }

    fn generate(
        &mut self,
        input: GenerateInput<'_>,
        abort: &std::sync::atomic::AtomicBool,
        on_start: &mut dyn FnMut(GenStart),
        on_token: &mut dyn FnMut(EngineToken) -> bool,
    ) -> Result<GenStats, EngineError> {
        let prompt = input
            .messages
            .iter()
            .map(|message| format!("[{}] {}", message.role, message.content))
            .collect::<Vec<_>>()
            .join("\n");
        self.prompts.lock().unwrap().push(prompt);
        self.inner.reply = vec![
            self.replies
                .pop_front()
                .unwrap_or_else(|| self.fallback.clone()),
        ];
        self.inner.generate(input, abort, on_start, on_token)
    }

    fn embed(
        &mut self,
        input: EmbedInput<'_>,
        abort: &std::sync::atomic::AtomicBool,
    ) -> Result<EmbedStats, EngineError> {
        self.inner.embed(input, abort)
    }

    fn supports_embed(&self) -> bool {
        self.inner.supports_embed()
    }

    fn active_model(&self) -> Option<&str> {
        self.inner.active_model()
    }
}
