//! Model manifest: metadata for one GGUF model in the PC repository.
//!
//! The JSON Schema in `schemas/model-manifest.schema.json` is generated from
//! these types by `schemars` (see the tests below). Always validate with
//! [`ModelManifest::validate`] before accepting a manifest into the repo.

use serde::{Deserialize, Serialize};

/// Where a model file can be fetched from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// PC file server on the LAN.
    Lan,
    /// Hugging Face or a compatible mirror.
    Hf,
    /// Local path on the PC.
    Local,
}

/// One download source for a model file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ModelSource {
    pub kind: SourceKind,
    #[cfg_attr(test, schemars(length(min = 1)))]
    pub url: String,
    /// Lower is tried first.
    #[serde(default)]
    pub priority: u32,
}

impl ModelSource {
    /// A URL a phone can fetch over HTTP(S) without the PC's file server.
    pub fn is_remote_http(&self) -> bool {
        self.url.starts_with("http://") || self.url.starts_with("https://")
    }
}

/// Pinned default text-embedding model id for PC routing and knowledge bases.
///
/// BGE-M3 is the short-term house choice for Chinese/multilingual retrieval:
/// - strong Chinese + multilingual recall (catalog minilm / bge-small-en are
///   English-centric; nomic leans English; EmbeddingGemma needs task prompt
///   prefixes that the current pipeline does not inject);
/// - needs no query/passage instruction prefix, so ingestion and query share
///   the exact same plain-text encoding path;
/// - 1024 dims, 8192 context (`n_ctx_default` 2048), ~437 MB at Q4_K_M.
pub const DEFAULT_EMBEDDING_MODEL_ID: &str = "bge-m3-q4_k_m";

/// What a model is used for: chat/text generation or text embeddings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ModelType {
    /// Chat / text generation model (default for legacy manifests).
    #[default]
    Chat,
    /// Text embedding model for vector search and retrieval.
    Embedding,
}

/// Manifest for a single GGUF model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ModelManifest {
    /// Stable identifier, e.g. `qwen2.5-7b-instruct-q4_k_m`.
    #[cfg_attr(test, schemars(regex(pattern = r"^[a-z0-9][a-z0-9._-]{0,127}$")))]
    pub id: String,
    pub display_name: String,
    /// Model category (`"chat"` or `"embedding"`). Defaults to `"chat"` when omitted.
    #[serde(default)]
    pub model_type: ModelType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// Parameter count in billions, informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_b: Option<f32>,
    /// Quantization label, e.g. `Q4_K_M`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quant: Option<String>,
    /// File name inside the model directory; must end with `.gguf`.
    #[cfg_attr(test, schemars(regex(pattern = r"\.gguf$")))]
    pub file: String,
    #[cfg_attr(test, schemars(range(min = 1)))]
    pub size_bytes: u64,
    /// Lowercase hex SHA-256 of the model file.
    #[cfg_attr(test, schemars(regex(pattern = r"^[a-f0-9]{64}$")))]
    pub sha256: String,
    /// Maximum supported context length.
    #[cfg_attr(test, schemars(range(min = 512)))]
    pub n_ctx_max: u32,
    /// Context length used when the client does not specify one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx_default: Option<u32>,
    /// Chat template name or inline template; overrides GGUF metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_template: Option<String>,
    /// Multimodal projector file, if any (V3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mmproj: Option<String>,
    /// Model logo: an `http(s)` image URL, or a short builtin badge key
    /// (`qwen`, `llama`, ...) the UI renders itself. Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    /// Minimum free RAM on the phone to run this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ram_mb: Option<u64>,
    /// Minimum free disk to sync this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_mb: Option<u64>,
    /// Minimum llama.cpp build that can load this GGUF.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llama_cpp_min_build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// At least one source is required.
    #[cfg_attr(test, schemars(length(min = 1)))]
    pub sources: Vec<ModelSource>,
}

impl ModelManifest {
    /// Parse and validate a manifest from JSON.
    pub fn from_json(json: &str) -> Result<Self, ManifestError> {
        let manifest: Self = serde_json::from_str(json)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Whether this is a chat / text-generation model.
    pub fn is_chat(&self) -> bool {
        self.model_type == ModelType::Chat
    }

    /// Whether this is a text embedding model.
    pub fn is_embedding(&self) -> bool {
        self.model_type == ModelType::Embedding
    }

    /// Whether the model's logo is a local image file name.
    ///
    /// A `logo` that is an http(s) URL or a builtin badge key returns `None`.
    pub fn logo_file(&self) -> Option<&str> {
        let logo = self.logo.as_deref()?;
        // Plain token only: a URL or a path is never a local file name.
        if !logo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return None;
        }
        let ext = logo.rsplit_once('.')?.1.to_ascii_lowercase();
        matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "svg" | "gif"
        )
        .then_some(logo)
    }

    /// Resolve the context length to pass when loading this model.
    ///
    /// An explicit caller `requested` value wins, then `n_ctx_default` from
    /// `catalog.json`, then the router/worker `fallback`. The result is always
    /// capped by `n_ctx_max`.
    pub fn resolve_n_ctx(&self, requested: Option<u32>, fallback: u32) -> u32 {
        let ctx = requested
            .filter(|n| *n > 0)
            .or(self.n_ctx_default.filter(|n| *n > 0))
            .unwrap_or(fallback);
        if self.n_ctx_max > 0 {
            ctx.min(self.n_ctx_max)
        } else {
            ctx
        }
    }

    /// Validate all invariants required by the repository and workers.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if !is_valid_id(&self.id) {
            return Err(ManifestError::InvalidId(self.id.clone()));
        }
        if self.display_name.trim().is_empty() {
            return Err(ManifestError::EmptyDisplayName);
        }
        if !self.file.ends_with(".gguf") {
            return Err(ManifestError::InvalidFile(self.file.clone()));
        }
        if self.size_bytes == 0 {
            return Err(ManifestError::EmptyFile);
        }
        if !is_valid_sha256(&self.sha256) {
            return Err(ManifestError::InvalidSha256(self.sha256.clone()));
        }
        if self.n_ctx_max < 512 {
            return Err(ManifestError::InvalidContext);
        }
        if let Some(n) = self.n_ctx_default
            && n > self.n_ctx_max
        {
            return Err(ManifestError::DefaultContextTooLarge);
        }
        if self.sources.is_empty() {
            return Err(ManifestError::NoSources);
        }
        if let Some(logo) = &self.logo {
            // A URL is rendered by the UI; anything else is a builtin badge
            // key, so it must be a plain token (never a path).
            let url = logo.starts_with("http://") || logo.starts_with("https://");
            let badge = !logo.is_empty()
                && logo
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if !url && !badge {
                return Err(ManifestError::InvalidLogo(logo.clone()));
            }
        }
        for source in &self.sources {
            if source.url.trim().is_empty() {
                return Err(ManifestError::EmptySourceUrl);
            }
        }
        Ok(())
    }
}

/// `[a-z0-9][a-z0-9._-]{0,127}`
pub fn is_valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if id.len() > 128 {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// Exactly 64 lowercase hex characters.
pub fn is_valid_sha256(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Manifest validation failures.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("id must match [a-z0-9][a-z0-9._-]{{0,127}}, got {0:?}")]
    InvalidId(String),
    #[error("display_name must not be empty")]
    EmptyDisplayName,
    #[error("file must end with .gguf, got {0:?}")]
    InvalidFile(String),
    #[error("size_bytes must be greater than zero")]
    EmptyFile,
    #[error("sha256 must be 64 lowercase hex characters, got {0:?}")]
    InvalidSha256(String),
    #[error("n_ctx_max must be at least 512")]
    InvalidContext,
    #[error("n_ctx_default must not exceed n_ctx_max")]
    DefaultContextTooLarge,
    #[error("at least one source is required")]
    NoSources,
    #[error("source url must not be empty")]
    EmptySourceUrl,
    #[error("logo must be an http(s) URL or a plain badge key, got {0:?}")]
    InvalidLogo(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample() -> ModelManifest {
        ModelManifest {
            id: "qwen2.5-7b-instruct-q4_k_m".into(),
            display_name: "Qwen2.5 7B Instruct (Q4_K_M)".into(),
            model_type: ModelType::Chat,
            family: Some("qwen2.5".into()),
            params_b: Some(7.6),
            quant: Some("Q4_K_M".into()),
            file: "qwen2.5-7b-instruct-q4_k_m.gguf".into(),
            size_bytes: 4_683_072_000,
            sha256: SHA.into(),
            n_ctx_max: 32768,
            n_ctx_default: Some(8192),
            chat_template: Some("chatml".into()),
            mmproj: None,
            min_ram_mb: Some(6144),
            min_free_disk_mb: Some(5500),
            llama_cpp_min_build: Some("b4000".into()),
            license: Some("apache-2.0".into()),
            logo: Some("qwen".into()),
            sources: vec![
                ModelSource {
                    kind: SourceKind::Lan,
                    url: "http://pc.local:8443/m.gguf".into(),
                    priority: 0,
                },
                ModelSource {
                    kind: SourceKind::Hf,
                    url: "https://huggingface.co/x".into(),
                    priority: 1,
                },
            ],
        }
    }

    #[test]
    fn valid_manifest_roundtrips() {
        let m = sample();
        m.validate().unwrap();
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(ModelManifest::from_json(&json).unwrap(), m);
    }

    #[test]
    fn model_type_defaults_to_chat_and_roundtrips_embedding() {
        let m = sample();
        let mut value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(value["model_type"], "chat");
        assert!(m.is_chat() && !m.is_embedding());

        // Legacy manifests without `model_type` parse as chat.
        value.as_object_mut().unwrap().remove("model_type");
        let legacy = ModelManifest::from_json(&value.to_string()).unwrap();
        assert_eq!(legacy.model_type, ModelType::Chat);
        assert!(legacy.is_chat());

        value["model_type"] = serde_json::json!("embedding");
        let embed = ModelManifest::from_json(&value.to_string()).unwrap();
        assert_eq!(embed.model_type, ModelType::Embedding);
        assert!(embed.is_embedding() && !embed.is_chat());
    }

    #[test]
    fn rejects_bad_id() {
        let mut m = sample();
        m.id = "Qwen 7B".into();
        assert!(matches!(m.validate(), Err(ManifestError::InvalidId(_))));
    }

    #[test]
    fn rejects_non_gguf_file() {
        let mut m = sample();
        m.file = "model.bin".into();
        assert!(matches!(m.validate(), Err(ManifestError::InvalidFile(_))));
    }

    #[test]
    fn rejects_uppercase_sha() {
        let mut m = sample();
        m.sha256 = SHA.to_uppercase();
        assert!(matches!(m.validate(), Err(ManifestError::InvalidSha256(_))));
    }

    #[test]
    fn rejects_default_context_over_max() {
        let mut m = sample();
        m.n_ctx_default = Some(m.n_ctx_max + 1);
        assert!(matches!(
            m.validate(),
            Err(ManifestError::DefaultContextTooLarge)
        ));
    }

    #[test]
    fn logo_accepts_a_badge_or_a_url() {
        let mut m = sample();
        m.logo = Some("qwen".into());
        m.validate().unwrap();
        m.logo = Some("https://example.com/qwen.png".into());
        m.validate().unwrap();
        // Paths and other schemes are rejected: the value is a badge key or
        // an http(s) URL, never a local path.
        for bad in ["../escape", "file:///etc/passwd", "", "a/b"] {
            m.logo = Some(bad.into());
            assert!(
                matches!(m.validate(), Err(ManifestError::InvalidLogo(_))),
                "{bad:?} must be rejected"
            );
        }

        // Only a plain image file name is a local logo; URLs and badges are not.
        m.logo = Some("logo.png".into());
        m.validate().unwrap();
        assert_eq!(m.logo_file(), Some("logo.png"));
        m.logo = Some("qwen".into());
        assert_eq!(m.logo_file(), None);
        m.logo = Some("https://example.com/qwen.svg".into());
        m.validate().unwrap();
        assert_eq!(m.logo_file(), None, "a URL is not a local file");
    }

    #[test]
    fn resolve_n_ctx_prefers_request_then_default_then_fallback_capped_by_max() {
        let m = sample(); // n_ctx_default = 8192, n_ctx_max = 32768
        assert_eq!(m.resolve_n_ctx(Some(4096), 16384), 4096);
        assert_eq!(m.resolve_n_ctx(None, 16384), 8192);
        assert_eq!(m.resolve_n_ctx(Some(0), 16384), 8192);
        assert_eq!(m.resolve_n_ctx(None, 65536), 8192); // default wins over fallback
        assert_eq!(m.resolve_n_ctx(Some(65536), 16384), 32768); // capped by n_ctx_max

        let mut no_default = m.clone();
        no_default.n_ctx_default = None;
        assert_eq!(no_default.resolve_n_ctx(None, 16384), 16384);
        assert_eq!(no_default.resolve_n_ctx(None, 65536), 32768);

        let mut small = m.clone();
        small.n_ctx_max = 2048;
        small.n_ctx_default = Some(4096);
        assert_eq!(small.resolve_n_ctx(None, 8192), 2048);
    }

    #[test]
    fn rejects_no_sources() {
        let mut m = sample();
        m.sources.clear();
        assert!(matches!(m.validate(), Err(ManifestError::NoSources)));
    }

    #[test]
    fn id_rules() {
        assert!(is_valid_id("qwen2.5-7b_q4"));
        assert!(!is_valid_id(""));
        assert!(!is_valid_id("-leading"));
        assert!(!is_valid_id("Upper"));
        assert!(!is_valid_id(&"a".repeat(129)));
    }

    /// The checked-in JSON Schema, generated from the types above.
    fn manifest_schema() -> serde_json::Value {
        let mut schema = serde_json::to_value(schemars::schema_for!(ModelManifest)).unwrap();
        let object = schema.as_object_mut().expect("root schema is an object");
        object.insert(
            "$id".into(),
            serde_json::json!("https://bicycle.local/schemas/model-manifest.schema.json"),
        );
        object.insert("title".into(), serde_json::json!("Bicycle Model Manifest"));
        object.insert(
            "description".into(),
            serde_json::json!(
                "Metadata for one GGUF model in the PC repository. Generated from \
                 crates/protocol/src/manifest.rs by schemars; do not edit by hand."
            ),
        );
        schema
    }

    #[test]
    fn checked_in_schema_matches_the_types() {
        let checked_in: serde_json::Value =
            serde_json::from_str(include_str!("../schemas/model-manifest.schema.json")).unwrap();
        assert_eq!(
            checked_in,
            manifest_schema(),
            "schemas/model-manifest.schema.json is stale; regenerate with \
             `cargo test -p bicycle-protocol regenerate_manifest_schema -- --ignored`"
        );
    }

    #[test]
    #[ignore = "regenerates crates/protocol/schemas/model-manifest.schema.json"]
    fn regenerate_manifest_schema() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("schemas/model-manifest.schema.json");
        let json = serde_json::to_string_pretty(&manifest_schema()).unwrap();
        std::fs::write(path, json + "\n").unwrap();
    }
}
