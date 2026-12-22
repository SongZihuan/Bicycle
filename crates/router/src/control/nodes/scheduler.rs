//! Worker pool and request routing.
//!
//! V1 runs with a single phone, but the routing rules are written for many:
//! model match, session affinity, health gating (battery/thermal) and load
//! balancing by relative compute.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use bicycle_protocol::state::Backend;
use serde::{Deserialize, Serialize};

/// Below this battery level a worker stops accepting new work.
pub const MIN_BATTERY_PERCENT: u32 = 20;
/// Above this temperature a worker stops accepting new work.
pub const MAX_TEMP_C: f32 = 45.0;

/// Snapshot of one connected phone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub device_id: String,
    pub name: String,
    pub online: bool,
    pub installed_models: Vec<String>,
    pub active_model: Option<String>,
    pub queue_depth: u32,
    pub battery_percent: u32,
    pub temp_c: f32,
    /// Measured decode speed, tokens/second.
    pub tokens_per_sec: f32,
    pub backend: Backend,
    /// Relative compute score, `1.0` = baseline phone.
    pub compute_factor: f32,
    /// Model load/switch operations in progress; new requests must not be
    /// placed while it is non-zero.
    ///
    /// Shared with the [`SwitchGuard`]s handed to callers, so the count is
    /// updated without the scheduler lock and survives a dropped future.
    #[serde(skip)]
    pub switching: Arc<AtomicU32>,
    /// Requests placed on this worker that have not finished yet.
    ///
    /// Shared with the [`WorkerLease`]s handed to dispatchers, so it is
    /// updated without the scheduler lock.
    #[serde(skip)]
    pub inflight: Arc<AtomicU32>,
}

/// Keeps one slot on a worker reserved; releases it on drop.
#[derive(Debug)]
pub struct WorkerLease {
    inflight: Arc<AtomicU32>,
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        self.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Marks a worker as switching for as long as it lives; releases on drop,
/// including when the request is cancelled or panics mid-load.
#[derive(Debug)]
pub struct SwitchGuard {
    switching: Arc<AtomicU32>,
}

impl Drop for SwitchGuard {
    fn drop(&mut self) {
        self.switching.fetch_sub(1, Ordering::Relaxed);
    }
}

impl WorkerInfo {
    pub fn new(device_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            device_id: device_id.into(),
            name: name.into(),
            online: true,
            installed_models: Vec::new(),
            active_model: None,
            queue_depth: 0,
            battery_percent: 100,
            temp_c: 30.0,
            tokens_per_sec: 10.0,
            backend: Backend::Cpu,
            compute_factor: 1.0,
            switching: Arc::new(AtomicU32::new(0)),
            inflight: Arc::new(AtomicU32::new(0)),
        }
    }

    /// A model load/switch is in progress on this worker.
    pub fn is_switching(&self) -> bool {
        self.switching.load(Ordering::Relaxed) > 0
    }

    /// The model is on this worker's disk (it may still need a load).
    pub fn can_serve(&self, model_id: &str) -> bool {
        self.online && self.installed_models.iter().any(|m| m == model_id)
    }

    /// The model is loaded and ready: a request can be dispatched directly.
    pub fn is_ready(&self, model_id: &str) -> bool {
        self.online && self.active_model.as_deref() == Some(model_id)
    }

    /// Battery and thermal headroom for new requests.
    pub fn is_healthy(&self) -> bool {
        self.battery_percent >= MIN_BATTERY_PERCENT && self.temp_c <= MAX_TEMP_C
    }

    /// Lower is better: placed plus queued work divided by relative compute.
    pub fn load_score(&self) -> f32 {
        let inflight = self.inflight.load(Ordering::Relaxed) as f32;
        (inflight + self.queue_depth as f32 + 1.0) / self.compute_factor.max(0.1)
    }
}

/// A request to place.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RouteRequest {
    pub session_id: String,
    pub model_id: String,
    /// Worker the caller would rather use (a routing rule's `device`).
    /// Honored when that worker is capable and healthy; otherwise the normal
    /// placement order applies, so a policy hint never fails a request.
    pub preferred_device: Option<String>,
}

/// Where a request was placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDecision {
    pub device_id: String,
    /// True when the session was already pinned to this device.
    pub reused_session: bool,
    /// The worker has the model on disk but not loaded; the caller must switch
    /// it before dispatching the generation.
    pub needs_load: bool,
}

/// Worker pool plus per-session placement memory.
#[derive(Debug, Default)]
pub struct Scheduler {
    pub workers: BTreeMap<String, WorkerInfo>,
    /// session_id -> device_id
    pub affinity: BTreeMap<String, String>,
}

impl Scheduler {
    pub fn upsert_worker(&mut self, info: WorkerInfo) {
        self.workers.insert(info.device_id.clone(), info);
    }

    /// Remove a worker and any session pinning pointing at it.
    pub fn remove_worker(&mut self, device_id: &str) -> Option<WorkerInfo> {
        self.affinity.retain(|_, bound| bound != device_id);
        self.workers.remove(device_id)
    }

    pub fn worker(&self, device_id: &str) -> Option<&WorkerInfo> {
        self.workers.get(device_id)
    }

    pub fn workers(&self) -> impl Iterator<Item = &WorkerInfo> {
        self.workers.values()
    }

    /// Forget a session's placement (on close or model switch).
    pub fn release_session(&mut self, session_id: &str) {
        self.affinity.remove(session_id);
    }

    pub fn worker_mut(&mut self, device_id: &str) -> Option<&mut WorkerInfo> {
        self.workers.get_mut(device_id)
    }

    /// Update the model a worker is known to have loaded.
    ///
    /// A change means the worker rebuilt its context, so every session KV
    /// pinned to it is gone and the affinity entries are dropped.
    pub fn set_active_model(&mut self, device_id: &str, model: Option<String>) {
        let changed = self
            .workers
            .get(device_id)
            .is_some_and(|worker| worker.active_model != model);
        if let Some(worker) = self.workers.get_mut(device_id) {
            worker.active_model = model;
        }
        if changed {
            self.affinity.retain(|_, bound| bound != device_id);
        }
    }

    /// Mark a worker as loading/switching, which removes it from routing.
    ///
    /// The reservation lasts until the returned guard drops, so a cancelled
    /// request cannot leave the worker unroutable.
    pub fn begin_switch(&self, device_id: &str) -> Option<SwitchGuard> {
        let worker = self.workers.get(device_id)?;
        worker.switching.fetch_add(1, Ordering::Relaxed);
        Some(SwitchGuard {
            switching: worker.switching.clone(),
        })
    }

    /// Reserve one request slot on `device_id`.
    ///
    /// The lease raises the worker's load score until it is dropped, when the
    /// generation ends.
    pub fn reserve(&self, device_id: &str) -> Option<WorkerLease> {
        let worker = self.workers.get(device_id)?;
        worker.inflight.fetch_add(1, Ordering::Relaxed);
        Some(WorkerLease {
            inflight: worker.inflight.clone(),
        })
    }

    /// Place a request.
    ///
    /// Order: capable worker -> healthy worker -> session affinity (only when
    /// that worker already has the model loaded) -> ready worker -> lowest
    /// load score. A returned [`RouteDecision::needs_load`] means the caller
    /// must load the model on the chosen worker first.
    pub fn route(&mut self, req: &RouteRequest) -> Result<RouteDecision, RouteError> {
        self.route_excluding(req, &[])
    }

    /// Like [`Scheduler::route_excluding`], but when the placement needs a
    /// model load the worker is reserved for the switch in the same lock
    /// acquisition, so no second request can slip in before the load starts.
    pub fn route_and_hold_switch(
        &mut self,
        req: &RouteRequest,
        excluded: &[String],
    ) -> Result<(RouteDecision, Option<SwitchGuard>), RouteError> {
        let decision = self.route_excluding(req, excluded)?;
        let guard = if decision.needs_load {
            self.begin_switch(&decision.device_id)
        } else {
            None
        };
        Ok((decision, guard))
    }

    /// Like [`Scheduler::route`], but never picks a device in `excluded`
    /// (used to retry a request on another worker).
    pub fn route_excluding(
        &mut self,
        req: &RouteRequest,
        excluded: &[String],
    ) -> Result<RouteDecision, RouteError> {
        let capable: Vec<&WorkerInfo> = self
            .workers
            .values()
            .filter(|w| w.can_serve(&req.model_id) && !excluded.contains(&w.device_id))
            .collect();
        if capable.is_empty() {
            return Err(RouteError::NoWorkerForModel(req.model_id.clone()));
        }

        let healthy: Vec<&WorkerInfo> = capable
            .iter()
            .copied()
            .filter(|w| w.is_healthy() && !w.is_switching())
            .collect();
        if healthy.is_empty() {
            let reason = if capable.iter().any(|w| w.is_healthy()) {
                RouteError::AllWorkersBusy(req.model_id.clone())
            } else {
                RouteError::AllWorkersUnhealthy(req.model_id.clone())
            };
            return Err(reason);
        }

        // A routing rule's preferred node wins over load balancing, but only
        // while it can actually serve: a stale hint must not fail the request.
        if let Some(preferred) = req.preferred_device.as_deref()
            && let Some(worker) = healthy.iter().find(|w| w.device_id == preferred)
        {
            let ready = worker.is_ready(&req.model_id);
            let reused_session = ready
                && self
                    .affinity
                    .get(&req.session_id)
                    .is_some_and(|bound| bound == preferred);
            self.affinity
                .insert(req.session_id.clone(), preferred.to_owned());
            return Ok(RouteDecision {
                device_id: preferred.to_owned(),
                reused_session,
                needs_load: !ready,
            });
        }

        // Affinity only pays off when the pinned worker still holds the model
        // (and therefore the session's KV cache).
        if let Some(bound) = self.affinity.get(&req.session_id)
            && let Some(worker) = healthy
                .iter()
                .find(|w| &w.device_id == bound && w.is_ready(&req.model_id))
        {
            return Ok(RouteDecision {
                device_id: worker.device_id.clone(),
                reused_session: true,
                needs_load: false,
            });
        }

        // Prefer a worker that can serve without a model switch.
        if let Some(worker) = healthy
            .iter()
            .filter(|w| w.is_ready(&req.model_id))
            .min_by(|a, b| a.load_score().total_cmp(&b.load_score()))
        {
            let device_id = worker.device_id.clone();
            self.affinity
                .insert(req.session_id.clone(), device_id.clone());
            return Ok(RouteDecision {
                device_id,
                reused_session: false,
                needs_load: false,
            });
        }

        // Nothing is loaded yet: pick the least loaded capable worker and let
        // the caller switch it.
        let best = healthy
            .iter()
            .min_by(|a, b| a.load_score().total_cmp(&b.load_score()))
            .expect("healthy is non-empty")
            .device_id
            .clone();
        self.affinity.insert(req.session_id.clone(), best.clone());
        Ok(RouteDecision {
            device_id: best,
            reused_session: false,
            needs_load: true,
        })
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RouteError {
    #[error("no online worker has model {0:?}")]
    NoWorkerForModel(String),
    #[error("all workers for model {0:?} are unhealthy (battery/thermal)")]
    AllWorkersUnhealthy(String),
    #[error("all workers for model {0:?} are busy switching models")]
    AllWorkersBusy(String),
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
