//! Throttled device telemetry reporting over the session's frame channel.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use bicycle_protocol::v1::{Backend, DeviceStatus, RuntimeState, WorkerMessage, worker_message};
use tokio::sync::mpsc;

use super::{
    runner::RunnerHandle,
    session::{DeviceFacts, LinkStatus, STATUS_MIN_INTERVAL},
};

/// Builds `DeviceStatus` from shared live state and pushes it when it has
/// news: lifecycle transitions, significant telemetry changes or explicit
/// requests. Unchanged snapshots are never sent twice.
#[derive(Clone)]
pub struct StatusReporter {
    pub(crate) device_id: String,
    pub(crate) backend: Backend,
    pub(crate) facts: Arc<Mutex<DeviceFacts>>,
    pub(crate) installed: Arc<Mutex<Vec<String>>>,
    pub(crate) runner: RunnerHandle,
    pub(crate) commands: mpsc::Sender<WorkerMessage>,
    /// Whether a router is connected; status queued while offline is stale
    /// and the reconnect snapshot covers it instead.
    pub(crate) link: LinkStatus,
    /// Last snapshot actually queued, to drop duplicates.
    pub(crate) last_sent: Arc<Mutex<Option<DeviceStatus>>>,
    /// When the last frame was queued, for the telemetry throttle.
    pub(crate) last_push: Arc<Mutex<Option<Instant>>>,
    /// A significant change was throttled and still owes the router a frame.
    pub(crate) pending: Arc<AtomicBool>,
}

impl StatusReporter {
    pub fn device_status(&self) -> DeviceStatus {
        let facts = *self.facts.lock().expect("device facts poisoned");
        let runner = self.runner.status();
        let runtime_state = match runner.lifecycle {
            crate::lifecycle::Lifecycle::Unloaded => RuntimeState::Unloaded,
            crate::lifecycle::Lifecycle::Loading => RuntimeState::Loading,
            crate::lifecycle::Lifecycle::Ready => RuntimeState::Ready,
            crate::lifecycle::Lifecycle::Unloading => RuntimeState::Unloading,
            crate::lifecycle::Lifecycle::Failed => RuntimeState::Failed,
        };
        let engine_params = self
            .runner
            .engine_params()
            .filter(|_| runner.active_model.is_some());
        let n_ctx = engine_params.as_ref().map(|p| p.n_ctx).unwrap_or(0);
        DeviceStatus {
            device_id: self.device_id.clone(),
            active_model: runner.active_model.unwrap_or_default(),
            installed_models: self
                .installed
                .lock()
                .expect("installed models poisoned")
                .clone(),
            battery_percent: facts.battery_percent,
            temp_c: facts.temp_c,
            disk_free_bytes: facts.disk_free_bytes,
            ram_free_bytes: facts.ram_free_bytes,
            queue_depth: self.runner.queue_depth(),
            tokens_per_sec: runner.tokens_per_sec,
            backend: self.backend as i32,
            runtime_state: runtime_state as i32,
            n_ctx,
            engine_params,
        }
    }

    pub(crate) fn facts(&self) -> DeviceFacts {
        *self.facts.lock().expect("device facts poisoned")
    }

    /// Queue a status frame when it carries news. `force` skips the throttle
    /// (lifecycle transitions, explicit requests); the unchanged-snapshot
    /// check always applies.
    pub(crate) fn publish(&self, force: bool) {
        if !self.link.is_online() {
            return;
        }
        let status = self.device_status();
        if self
            .last_sent
            .lock()
            .expect("status dedupe poisoned")
            .as_ref()
            == Some(&status)
        {
            self.pending.store(false, Ordering::Relaxed);
            return;
        }
        if !force
            && self
                .last_push
                .lock()
                .expect("status throttle poisoned")
                .is_some_and(|at| at.elapsed() < STATUS_MIN_INTERVAL)
        {
            self.pending.store(true, Ordering::Relaxed);
            return;
        }
        let frame = WorkerMessage::session(worker_message::Body::Status(status.clone()));
        if self.commands.try_send(frame).is_err() {
            return;
        }
        *self.last_sent.lock().expect("status dedupe poisoned") = Some(status);
        *self.last_push.lock().expect("status throttle poisoned") = Some(Instant::now());
        self.pending.store(false, Ordering::Relaxed);
    }

    /// Adopt fresh platform facts and push when they matter.
    pub(crate) fn update_facts(&self, next: DeviceFacts) {
        let (significant, urgent) = {
            let mut facts = self.facts.lock().expect("device facts poisoned");
            let previous = *facts;
            *facts = next;
            (
                previous.differs_significantly(&next),
                previous.crosses_health_threshold(&next),
            )
        };
        if significant {
            self.pending.store(true, Ordering::Relaxed);
        }
        // A throttled change retries on the next tick, even when the tick
        // itself carries nothing new.
        if urgent {
            self.publish(true);
        } else if self.pending.load(Ordering::Relaxed) {
            self.publish(false);
        }
    }

    /// Forget what the router already knows: after a reconnect it has no
    /// state from the previous connection.
    pub(crate) fn reset(&self) {
        *self.last_sent.lock().expect("status dedupe poisoned") = None;
        *self.last_push.lock().expect("status throttle poisoned") = None;
        self.pending.store(false, Ordering::Relaxed);
    }
}

/// Platform-facing handle for live device facts.
///
/// Android calls [`Self::update_facts`] from its service ticker; frames go to
/// the router only when the values changed enough to matter.
#[derive(Clone)]
pub struct DeviceStatusHandle(pub(crate) StatusReporter);

impl DeviceStatusHandle {
    pub fn update_facts(&self, facts: DeviceFacts) {
        self.0.update_facts(facts);
    }

    /// Force a snapshot even without a significant change (e.g. after the
    /// app decides the router should see current numbers).
    pub fn publish(&self) {
        self.0.publish(true);
    }
}
