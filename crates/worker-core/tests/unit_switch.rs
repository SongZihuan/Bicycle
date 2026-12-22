
use bicycle_protocol::v1::BusyPolicy;
use bicycle_protocol::v1::SwitchPhase;
use bicycle_worker_core::switch::*;

#[test]
fn busy_policy_defaults_to_drain() {
    assert_eq!(busy_policy(0), BusyPolicy::Drain);
    assert_eq!(busy_policy(BusyPolicy::Drain as i32), BusyPolicy::Drain);
    assert_eq!(busy_policy(BusyPolicy::Cancel as i32), BusyPolicy::Cancel);
    assert_eq!(busy_policy(BusyPolicy::Queue as i32), BusyPolicy::Queue);
    // Unknown values are forward compatible.
    assert_eq!(busy_policy(99), BusyPolicy::Drain);
}

#[test]
fn full_sequence() {
    let mut machine = SwitchMachine::begin("b", Some("a".into()));
    assert_eq!(machine.phase(), SwitchPhase::Draining);
    for (next, expected) in [
        (SwitchPhase::Unloading, SwitchPhase::Unloading),
        (SwitchPhase::Loading, SwitchPhase::Loading),
        (SwitchPhase::Warmup, SwitchPhase::Warmup),
        (SwitchPhase::Ready, SwitchPhase::Ready),
    ] {
        assert_eq!(machine.advance(next).unwrap(), expected);
    }
    assert!(machine.is_terminal());
    assert_eq!(machine.target(), "b");
    assert_eq!(machine.previous(), Some("a"));
}

#[test]
fn unload_can_be_skipped() {
    let mut machine = SwitchMachine::begin("b", None);
    machine.advance(SwitchPhase::Loading).unwrap();
    machine.advance(SwitchPhase::Warmup).unwrap();
    machine.advance(SwitchPhase::Ready).unwrap();
}

#[test]
fn any_live_phase_can_fail() {
    for phases in [
        vec![SwitchPhase::Failed],
        vec![SwitchPhase::Unloading, SwitchPhase::Failed],
        vec![SwitchPhase::Loading, SwitchPhase::Failed],
        vec![
            SwitchPhase::Loading,
            SwitchPhase::Warmup,
            SwitchPhase::Failed,
        ],
    ] {
        let mut machine = SwitchMachine::begin("b", Some("a".into()));
        for phase in phases {
            machine.advance(phase).unwrap();
        }
        assert!(machine.is_terminal());
    }
}

#[test]
fn rejects_invalid_transitions() {
    assert!(transition(SwitchPhase::Draining, SwitchPhase::Warmup).is_err());
    assert!(transition(SwitchPhase::Unloading, SwitchPhase::Ready).is_err());
    assert!(transition(SwitchPhase::Warmup, SwitchPhase::Loading).is_err());
    assert!(transition(SwitchPhase::Ready, SwitchPhase::Failed).is_err());
    assert!(transition(SwitchPhase::Failed, SwitchPhase::Ready).is_err());
}
