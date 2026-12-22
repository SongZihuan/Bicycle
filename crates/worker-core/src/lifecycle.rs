//! Runtime lifecycle of the loaded model, with validated transitions.

use serde::{Deserialize, Serialize};

/// State of the model in the `:llm` process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    #[default]
    Unloaded,
    Loading,
    Ready,
    Unloading,
    Failed,
}

impl Lifecycle {
    pub const fn can_serve(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Events that drive lifecycle transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    LoadRequested,
    LoadSucceeded,
    UnloadRequested,
    UnloadSucceeded,
    Failed,
    Reset,
}

/// Apply one event to the lifecycle.
pub fn transition(current: Lifecycle, event: LifecycleEvent) -> Result<Lifecycle, TransitionError> {
    use Lifecycle as L;
    use LifecycleEvent as E;

    let next = match (current, event) {
        (L::Unloaded, E::LoadRequested) => L::Loading,
        (L::Loading, E::LoadSucceeded) => L::Ready,
        (L::Ready, E::UnloadRequested) => L::Unloading,
        (L::Unloading, E::UnloadSucceeded) => L::Unloaded,
        (L::Loading | L::Ready | L::Unloading, E::Failed) => L::Failed,
        (L::Failed, E::Reset) => L::Unloaded,
        _ => {
            return Err(TransitionError {
                from: current,
                event,
            });
        }
    };
    Ok(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid lifecycle transition: {from:?} + {event:?}")]
pub struct TransitionError {
    pub from: Lifecycle,
    pub event: LifecycleEvent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn happy_path() {
        let s = transition(Lifecycle::Unloaded, LifecycleEvent::LoadRequested).unwrap();
        assert_eq!(s, Lifecycle::Loading);
        let s = transition(s, LifecycleEvent::LoadSucceeded).unwrap();
        assert_eq!(s, Lifecycle::Ready);
        assert!(s.can_serve());
        let s = transition(s, LifecycleEvent::UnloadRequested).unwrap();
        assert_eq!(s, Lifecycle::Unloading);
        let s = transition(s, LifecycleEvent::UnloadSucceeded).unwrap();
        assert_eq!(s, Lifecycle::Unloaded);
    }

    #[test]
    fn failure_and_reset() {
        let s = transition(Lifecycle::Loading, LifecycleEvent::Failed).unwrap();
        assert_eq!(s, Lifecycle::Failed);
        assert!(!s.can_serve());
        let s = transition(s, LifecycleEvent::Reset).unwrap();
        assert_eq!(s, Lifecycle::Unloaded);
    }

    #[test]
    fn rejects_invalid_transitions() {
        assert!(transition(Lifecycle::Unloaded, LifecycleEvent::LoadSucceeded).is_err());
        assert!(transition(Lifecycle::Ready, LifecycleEvent::LoadRequested).is_err());
        assert!(transition(Lifecycle::Failed, LifecycleEvent::LoadRequested).is_err());
    }
}
