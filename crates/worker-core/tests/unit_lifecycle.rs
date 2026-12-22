
use bicycle_worker_core::lifecycle::*;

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
