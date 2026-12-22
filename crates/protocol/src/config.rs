//! Load and sampling configuration shared by router and workers.

use serde::{Deserialize, Serialize};

use crate::error::{ErrorCode, ProtocolError};

/// KV cache element type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KvType {
    /// Keep whatever the worker is tuned to (nothing requested).
    Unspecified,
    F16,
    Q8_0,
    Q4_0,
}

impl Default for KvType {
    /// Q8_0 roughly halves KV memory with negligible quality loss.
    fn default() -> Self {
        Self::Q8_0
    }
}

/// Options passed to the worker when loading a model.
///
/// Zero values mean "no override": the worker keeps its own tuning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadConfig {
    pub n_ctx: u32,
    /// Worker threads; `0` means auto (big cores minus one).
    pub n_threads: u32,
    /// Layers offloaded to the GPU backend; `0` keeps the worker's choice.
    pub n_gpu_layers: u32,
    pub kv_type: KvType,
    pub use_mmap: bool,
    pub use_mlock: bool,
}

impl Default for LoadConfig {
    fn default() -> Self {
        Self {
            n_ctx: 8192,
            n_threads: 0,
            n_gpu_layers: 0,
            kv_type: KvType::default(),
            use_mmap: true,
            use_mlock: false,
        }
    }
}

impl LoadConfig {
    /// A config that requests nothing: the worker keeps its own tuning.
    pub fn no_overrides() -> Self {
        Self {
            n_ctx: 0,
            n_threads: 0,
            n_gpu_layers: 0,
            kv_type: KvType::Unspecified,
            use_mmap: false,
            use_mlock: false,
        }
    }
}

/// Per-request sampling parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SamplingParams {
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: u32,
    pub repeat_penalty: f32,
    pub max_tokens: u32,
    /// `None` means a fresh random seed per request.
    pub seed: Option<u64>,
}

impl Default for SamplingParams {
    fn default() -> Self {
        Self {
            temperature: 0.7,
            top_p: 0.95,
            top_k: 40,
            repeat_penalty: 1.1,
            max_tokens: 4096,
            seed: None,
        }
    }
}

impl SamplingParams {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if !(0.0..=2.0).contains(&self.temperature) {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                "temperature must be in [0, 2]",
            ));
        }
        if !(0.0..=1.0).contains(&self.top_p) || self.top_p == 0.0 {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                "top_p must be in (0, 1]",
            ));
        }
        if self.top_k == 0 {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                "top_k must be greater than zero",
            ));
        }
        if self.repeat_penalty <= 0.0 {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                "repeat_penalty must be positive",
            ));
        }
        if self.max_tokens == 0 {
            return Err(ProtocolError::new(
                ErrorCode::Internal,
                "max_tokens must be greater than zero",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_defaults() {
        let load = LoadConfig::default();
        assert_eq!(load.n_ctx, 8192);
        assert_eq!(load.kv_type, KvType::Q8_0);
        assert!(load.use_mmap);
        assert!(!load.use_mlock);

        let sampling = SamplingParams::default();
        assert_eq!(sampling.temperature, 0.7);
        assert_eq!(sampling.top_p, 0.95);
        assert_eq!(sampling.top_k, 40);
        assert_eq!(sampling.repeat_penalty, 1.1);
        sampling.validate().unwrap();
    }

    #[test]
    fn rejects_invalid_sampling() {
        let bad = SamplingParams {
            temperature: 3.0,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let bad = SamplingParams {
            top_k: 0,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let bad = SamplingParams {
            max_tokens: 0,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}
