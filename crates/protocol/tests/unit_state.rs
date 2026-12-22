
use bicycle_protocol::state::*;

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
