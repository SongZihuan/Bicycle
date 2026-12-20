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
        let manifest: Self = serde_json::from_str(json).map_err(ManifestError::Json)?;
        manifest.validate()?;
        Ok(manifest)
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
    let Some(first) = chars.next() else { return false };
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
    Json(serde_json::Error),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample() -> ModelManifest {
        ModelManifest {
            id: "qwen2.5-7b-instruct-q4_k_m".into(),
            display_name: "Qwen2.5 7B Instruct (Q4_K_M)".into(),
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
            sources: vec![
                ModelSource { kind: SourceKind::Lan, url: "http://pc.local:8443/m.gguf".into(), priority: 0 },
                ModelSource { kind: SourceKind::Hf, url: "https://huggingface.co/x".into(), priority: 1 },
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
        assert!(matches!(m.validate(), Err(ManifestError::DefaultContextTooLarge)));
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
}
