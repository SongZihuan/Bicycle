//! Device-level model switch state machine (worker side).
//!
//! One switch walks `SwitchPhase`:
//!
//! ```text
//! DRAINING ──► UNLOADING ──► LOADING ──► WARMUP ──► READY
//!     │            │            │          │
//!     └────────────┴────────────┴──────────┴──► FAILED
//! ```
//!
//! `UNLOADING` is skipped when nothing is loaded. Failure is terminal: the
//! runner rolls the previous model back first and reports `FAILED` with the
//! reason in the event's error field.

use bicycle_protocol::v1::{BusyPolicy, SwitchPhase};

/// Resolve the proto enum, treating `UNSPECIFIED` as the default policy.
pub fn busy_policy(raw: i32) -> BusyPolicy {
    match BusyPolicy::try_from(raw) {
        Ok(BusyPolicy::Cancel) => BusyPolicy::Cancel,
        Ok(BusyPolicy::Queue) => BusyPolicy::Queue,
        _ => BusyPolicy::Drain,
    }
}

/// One switch operation: target model, the model it replaces and the last
/// phase reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchMachine {
    target: String,
    previous: Option<String>,
    phase: SwitchPhase,
}

impl SwitchMachine {
    /// Start a switch. The first phase is [`SwitchPhase::Draining`].
    pub fn begin(target: impl Into<String>, previous: Option<String>) -> Self {
        Self {
            target: target.into(),
            previous,
            phase: SwitchPhase::Draining,
        }
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn previous(&self) -> Option<&str> {
        self.previous.as_deref()
    }

    pub fn phase(&self) -> SwitchPhase {
        self.phase
    }

    pub fn is_terminal(&self) -> bool {
        is_terminal(self.phase)
    }

    /// Apply one phase. Returns the new phase or an error for an illegal move.
    pub fn advance(&mut self, next: SwitchPhase) -> Result<SwitchPhase, SwitchTransitionError> {
        self.phase = transition(self.phase, next)?;
        Ok(self.phase)
    }
}

/// Whether a phase ends the switch.
pub const fn is_terminal(phase: SwitchPhase) -> bool {
    matches!(phase, SwitchPhase::Ready | SwitchPhase::Failed)
}

/// Validate one phase transition.
pub fn transition(
    from: SwitchPhase,
    to: SwitchPhase,
) -> Result<SwitchPhase, SwitchTransitionError> {
    use SwitchPhase as P;

    let allowed = matches!(
        (from, to),
        (P::Draining, P::Unloading | P::Loading | P::Failed)
            | (P::Unloading, P::Loading | P::Failed)
            | (P::Loading, P::Warmup | P::Failed)
            | (P::Warmup, P::Ready | P::Failed)
    );
    if allowed {
        Ok(to)
    } else {
        Err(SwitchTransitionError { from, to })
    }
}

/// An illegal switch phase move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid switch transition: {from:?} -> {to:?}")]
pub struct SwitchTransitionError {
    pub from: SwitchPhase,
    pub to: SwitchPhase,
}
