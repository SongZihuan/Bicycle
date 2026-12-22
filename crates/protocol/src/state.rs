//! Shared state machines for model sync, switching and runtime.

use serde::{Deserialize, Serialize};

/// State of a model on the phone's disk.
///
/// `NotPresent -> Syncing -> Present`, `Present -> Evicted` by LRU,
/// any state can go to `Failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskState {
    NotPresent,
    Syncing,
    Present,
    Evicted,
    Failed,
}

impl DiskState {
    /// Whether the model file is complete and verified.
    pub const fn is_installed(self) -> bool {
        matches!(self, Self::Present)
    }
}

/// State of the model currently held in RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeState {
    Unloaded,
    Loading,
    Ready,
    Unloading,
}

impl RuntimeState {
    /// Whether new requests can be served.
    pub const fn can_serve(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Progress phases of a model sync from the PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPhase {
    Downloading,
    Verifying,
    Done,
    Failed,
}

impl SyncPhase {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }
}

/// Progress phases of a model switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchPhase {
    Draining,
    Unloading,
    Loading,
    Warmup,
    Ready,
    Failed,
}

impl SwitchPhase {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Ready | Self::Failed)
    }
}

/// What to do with an in-flight generation when a switch is requested.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusyPolicy {
    /// Let the running request finish first.
    #[default]
    Drain,
    /// Abort the running request immediately.
    Cancel,
    /// Queue the switch behind the running request.
    Queue,
}

/// Inference backend reported by a worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    #[default]
    Cpu,
    Vulkan,
    Metal,
    Qnn,
    CoreMl,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicates() {
        assert!(DiskState::Present.is_installed());
        assert!(!DiskState::Syncing.is_installed());
        assert!(RuntimeState::Ready.can_serve());
        assert!(SyncPhase::Done.is_terminal());
        assert!(!SyncPhase::Verifying.is_terminal());
        assert!(SwitchPhase::Failed.is_terminal());
        assert!(!SwitchPhase::Warmup.is_terminal());
    }

    #[test]
    fn defaults() {
        assert_eq!(BusyPolicy::default(), BusyPolicy::Drain);
        assert_eq!(Backend::default(), Backend::Cpu);
    }

    #[test]
    fn serde_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&SwitchPhase::Warmup).unwrap(),
            "\"warmup\""
        );
        assert_eq!(
            serde_json::to_string(&Backend::CoreMl).unwrap(),
            "\"core_ml\""
        );
    }
}
