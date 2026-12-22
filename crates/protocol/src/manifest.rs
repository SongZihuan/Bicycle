//! Model manifest: metadata for one GGUF model in the PC repository.
//!
//! Mirrors `schemas/model-manifest.schema.json`. Always validate with
//! [`ModelManifest::validate`] before accepting a manifest into the repo.

use serde::{Deserialize, Serialize};

/// Where a model file can be fetched from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
pub struct ModelSource {
    pub kind: SourceKind,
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

/// Manifest for a single GGUF model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelManifest {
    /// Stable identifier, e.g. `qwen2.5-7b-instruct-q4_k_m`.
    pub id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// Parameter count in billions, informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_b: Option<f32>,
    /// Quantization label, e.g. `Q4_K_M`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quant: Option<String>,
    /// File name inside the model directory; must end with `.gguf`.
    pub file: String,
    pub size_bytes: u64,
    /// Lowercase hex SHA-256 of the model file.
    pub sha256: String,
    /// Maximum supported context length.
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
    pub sources: Vec<ModelSource>,
}

impl ModelManifest {
    /// Parse and validate a manifest from JSON.
    pub fn from_json(json: &str) -> Result<Self, ManifestError> {
        let manifest: Self = serde_json::from_str(json)?;
        manifest.validate()?;
        Ok(manifest)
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
