//! Unit tests extracted from `src/` module `control::nodes::scheduler`.
//! Source module: `control::nodes::scheduler`

use bicycle_router::control::nodes::scheduler::*;

fn worker(id: &str, model: &str, queue: u32, compute: f32) -> WorkerInfo {
    let mut w = WorkerInfo::new(id, id);
    w.installed_models.push(model.to_owned());
    w.active_model = Some(model.to_owned());
    w.queue_depth = queue;
    w.compute_factor = compute;
    w
}

fn req(session: &str, model: &str) -> RouteRequest {
    RouteRequest {
        session_id: session.into(),
        model_id: model.into(),
        preferred_device: None,
    }
}

#[test]
fn routes_to_worker_with_model() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    s.upsert_worker(worker("b", "m2", 0, 1.0));

    let d = s.route(&req("s1", "m2")).unwrap();
    assert_eq!(d.device_id, "b");
    assert!(!d.reused_session);
}

#[test]
fn errors_when_no_worker_has_model() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    assert_eq!(
        s.route(&req("s1", "nope")),
        Err(RouteError::NoWorkerForModel("nope".into()))
    );
}

#[test]
fn session_affinity_sticks() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    s.upsert_worker(worker("b", "m1", 0, 1.0));

    let first = s.route(&req("s1", "m1")).unwrap();
    // Make the other worker look much better; affinity still wins.
    let other = if first.device_id == "a" { "b" } else { "a" };
    if let Some(w) = s.workers.get_mut(other) {
        w.compute_factor = 100.0;
    }
    let second = s.route(&req("s1", "m1")).unwrap();
    assert_eq!(second.device_id, first.device_id);
    assert!(second.reused_session);
}

#[test]
fn affinity_rebinds_when_worker_leaves() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    s.upsert_worker(worker("b", "m1", 0, 1.0));

    let first = s.route(&req("s1", "m1")).unwrap();
    s.remove_worker(&first.device_id);
    let second = s.route(&req("s1", "m1")).unwrap();
    assert_ne!(second.device_id, first.device_id);
    assert!(!second.reused_session);
}

#[test]
fn affinity_ignored_when_model_not_on_bound_worker() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    s.upsert_worker(worker("b", "m2", 0, 1.0));

    let first = s.route(&req("s1", "m1")).unwrap();
    assert_eq!(first.device_id, "a");
    let second = s.route(&req("s1", "m2")).unwrap();
    assert_eq!(second.device_id, "b");
    assert!(!second.reused_session);
}

#[test]
fn picks_lowest_load() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("slow", "m1", 0, 0.5));
    s.upsert_worker(worker("fast", "m1", 0, 2.0));
    assert_eq!(s.route(&req("s1", "m1")).unwrap().device_id, "fast");

    // A busy fast phone loses to an idle slow one.
    if let Some(w) = s.workers.get_mut("fast") {
        w.queue_depth = 10;
    }
    assert_eq!(s.route(&req("s2", "m1")).unwrap().device_id, "slow");
}

#[test]
fn health_gating() {
    let mut s = Scheduler::default();
    let mut low = worker("low", "m1", 0, 1.0);
    low.battery_percent = 5;
    s.upsert_worker(low);
    let mut hot = worker("hot", "m1", 0, 1.0);
    hot.temp_c = 50.0;
    s.upsert_worker(hot);

    assert_eq!(
        s.route(&req("s1", "m1")),
        Err(RouteError::AllWorkersUnhealthy("m1".into()))
    );

    s.upsert_worker(worker("ok", "m1", 0, 1.0));
    assert_eq!(s.route(&req("s1", "m1")).unwrap().device_id, "ok");
}

#[test]
fn release_session_rebinds() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    let first = s.route(&req("s1", "m1")).unwrap();
    s.release_session("s1");
    let second = s.route(&req("s1", "m1")).unwrap();
    assert_eq!(second.device_id, first.device_id);
    assert!(!second.reused_session);
}

#[test]
fn prefers_a_ready_worker_over_switching() {
    let mut s = Scheduler::default();
    let mut disk_only = worker("disk", "m1", 0, 1.0);
    disk_only.active_model = None;
    s.upsert_worker(disk_only);
    // The ready worker looks busy, but serving beats a 30s model switch.
    s.upsert_worker(worker("ready", "m1", 5, 1.0));

    let decision = s.route(&req("s1", "m1")).unwrap();
    assert_eq!(decision.device_id, "ready");
    assert!(!decision.needs_load);
}

#[test]
fn asks_for_a_load_when_no_worker_is_ready() {
    let mut s = Scheduler::default();
    let mut w = worker("a", "m1", 0, 1.0);
    w.active_model = None;
    s.upsert_worker(w);

    let decision = s.route(&req("s1", "m1")).unwrap();
    assert_eq!(decision.device_id, "a");
    assert!(decision.needs_load);
    assert!(!decision.reused_session);
}

#[test]
fn excluded_workers_are_skipped() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 2.0));
    s.upsert_worker(worker("b", "m1", 0, 0.5));
    assert_eq!(s.route(&req("s1", "m1")).unwrap().device_id, "a");

    let retry = s
        .route_excluding(&req("s2", "m1"), &["a".to_owned()])
        .unwrap();
    assert_eq!(retry.device_id, "b");
    assert_eq!(
        s.route_excluding(&req("s3", "m1"), &["a".to_owned(), "b".to_owned()]),
        Err(RouteError::NoWorkerForModel("m1".into()))
    );
}

#[test]
fn reservations_raise_the_load_until_dropped() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    s.upsert_worker(worker("b", "m1", 0, 1.0));

    let lease = s.reserve("a").unwrap();
    assert_eq!(s.route(&req("s1", "m1")).unwrap().device_id, "b");
    drop(lease);
    assert_eq!(s.route(&req("s2", "m1")).unwrap().device_id, "a");
}

#[test]
fn switching_workers_are_skipped() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    let guard = s.begin_switch("a").unwrap();
    assert_eq!(
        s.route(&req("s1", "m1")),
        Err(RouteError::AllWorkersBusy("m1".into()))
    );

    s.upsert_worker(worker("b", "m1", 0, 1.0));
    assert_eq!(s.route(&req("s1", "m1")).unwrap().device_id, "b");
    drop(guard);
    assert_eq!(s.route(&req("s2", "m1")).unwrap().device_id, "a");
}

#[test]
fn route_and_hold_switch_reserves_the_worker() {
    let mut s = Scheduler::default();
    let mut w = worker("a", "m1", 0, 1.0);
    w.active_model = None;
    s.upsert_worker(w);

    let (decision, guard) = s.route_and_hold_switch(&req("s1", "m1"), &[]).unwrap();
    assert!(decision.needs_load);
    assert!(guard.is_some());
    // A second request cannot slip in while the load is running.
    assert_eq!(
        s.route(&req("s2", "m1")),
        Err(RouteError::AllWorkersBusy("m1".into()))
    );
    drop(guard);
    assert!(s.route(&req("s2", "m1")).is_ok());
}

#[test]
fn a_switch_guard_releases_the_worker_when_dropped() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    let guard = s.begin_switch("a").unwrap();
    let second = s.begin_switch("a").unwrap();
    drop(guard);
    assert!(
        s.worker("a").unwrap().is_switching(),
        "one reservation is still held"
    );
    drop(second);
    assert!(!s.worker("a").unwrap().is_switching());
}

#[test]
fn affinity_is_ignored_when_the_bound_worker_is_not_ready() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("a", "m1", 0, 1.0));
    assert_eq!(s.route(&req("s1", "m1")).unwrap().device_id, "a");

    s.set_active_model("a", None);
    assert!(
        !s.affinity.contains_key("s1"),
        "placement is invalidated with the KV cache"
    );
    s.upsert_worker(worker("b", "m1", 0, 1.0));
    let decision = s.route(&req("s1", "m1")).unwrap();
    assert_eq!(decision.device_id, "b");
    assert!(!decision.reused_session);
    assert!(!decision.needs_load);
}

#[test]
fn preferred_device_wins_over_load_but_falls_back() {
    let mut s = Scheduler::default();
    s.upsert_worker(worker("fast", "m1", 0, 4.0));
    s.upsert_worker(worker("slow", "m1", 0, 0.5));

    let mut preferred = req("s1", "m1");
    preferred.preferred_device = Some("slow".into());
    assert_eq!(s.route(&preferred).unwrap().device_id, "slow");

    // The hint is only a preference: no model there means normal routing.
    let mut wrong_model = req("s2", "m2");
    wrong_model.preferred_device = Some("slow".into());
    s.upsert_worker(worker("other", "m2", 0, 1.0));
    assert_eq!(s.route(&wrong_model).unwrap().device_id, "other");

    // An unhealthy preferred worker is skipped too.
    if let Some(worker) = s.worker_mut("slow") {
        worker.battery_percent = 1;
    }
    let mut unhealthy = req("s3", "m1");
    unhealthy.preferred_device = Some("slow".into());
    assert_eq!(s.route(&unhealthy).unwrap().device_id, "fast");
}
