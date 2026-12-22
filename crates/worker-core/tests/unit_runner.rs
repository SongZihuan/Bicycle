//! Unit tests extracted from `src/` module `runner`.
//! Source module: `runner`

use bicycle_protocol::{
    config::LoadConfig,
    v1::{
        BusyPolicy, ErrorCode, GenerateRequest, RuntimeState, SwitchPhase, SwitchRequest,
        WorkerMessage, gen_event, worker_message,
    },
};
use bicycle_worker_core::engine::MockEngine;
use bicycle_worker_core::runner::*;
use bicycle_worker_core::{engine::Engine, lifecycle::Lifecycle};
use std::{sync::atomic::Ordering, time::Duration};
use tokio::sync::mpsc;

#[tokio::test]
async fn status_changes_wake_the_session() {
    let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 4);
    let (events, mut rx) = mpsc::channel(8);
    handle.set_status_notifier(events);
    let (frames, _frame_rx) = mpsc::channel(8);

    handle
        .load("load-1".into(), "m".into(), 4096, frames)
        .await
        .unwrap();

    // Loading and then Ready are signalled; lifecycle frames are urgent
    // so the session pushes them without waiting for the throttle.
    let urgent = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("a status notification arrives")
        .expect("the event channel stays open");
    assert!(urgent);
    wait_until(&handle, |status| status.lifecycle == Lifecycle::Ready).await;
}

fn request() -> GenerateRequest {
    GenerateRequest {
        model_id: "m".into(),
        messages: Vec::new(),
        ..GenerateRequest::default()
    }
}

#[tokio::test]
async fn generate_streams_started_tokens_finished() {
    let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 4);
    let (tx, mut rx) = mpsc::channel(32);
    handle
        .load("load-1".into(), "m".into(), 4096, tx.clone())
        .await
        .unwrap();

    // Drain the load frames.
    while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
        if matches!(frame.body, Some(worker_message::Body::ModelState(_))) {
            if let Some(worker_message::Body::ModelState(state)) = &frame.body
                && state.state == RuntimeState::Ready as i32
            {
                break;
            }
        }
    }

    handle
        .generate("gen-1".into(), request(), tx)
        .await
        .unwrap();
    let mut kinds = Vec::new();
    while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
        match frame.body {
            Some(worker_message::Body::GenEvent(event)) => match event.event {
                Some(gen_event::Event::Started(started)) => {
                    assert!(started.prompt_tokens > 0, "prompt size is reported");
                    assert!(!started.kv_reused, "the mock never reuses KV");
                    kinds.push("started");
                }
                Some(gen_event::Event::Token(_)) => kinds.push("token"),
                Some(gen_event::Event::Finished(_)) => {
                    kinds.push("finished");
                    break;
                }
                Some(gen_event::Event::Error(err)) => panic!("unexpected error: {err:?}"),
                None => {}
            },
            _ => {}
        }
    }
    assert_eq!(
        kinds,
        ["started", "token", "token", "token", "token", "finished"]
    );
}

#[tokio::test]
async fn unload_after_a_failed_load_still_releases_the_engine() {
    let engine = MockEngine::default().failing_load("bad");
    let unloads = engine.unloads.clone();
    let handle = RunnerHandle::spawn(Box::new(engine), 4);
    let (tx, mut rx) = mpsc::channel(32);

    handle
        .load("l1".into(), "bad".into(), 4096, tx.clone())
        .await
        .unwrap();
    while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
        if let Some(worker_message::Body::ModelState(state)) = &frame.body
            && state.state == RuntimeState::Failed as i32
        {
            break;
        }
    }

    let before = unloads.load(Ordering::Relaxed);
    handle.unload("u1".into(), tx).await.unwrap();
    while let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
        if let Some(worker_message::Body::ModelState(state)) = &frame.body
            && state.state == RuntimeState::Unloaded as i32
        {
            break;
        }
    }
    assert!(
        unloads.load(Ordering::Relaxed) > before,
        "the engine is released even when the lifecycle is Failed"
    );
}

#[tokio::test]
async fn queue_full_is_reported() {
    let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 1);
    let (tx, _rx) = mpsc::channel(8);
    handle
        .load("l1".into(), "m".into(), 4096, tx.clone())
        .await
        .unwrap();
    // The runner may have picked the first command already; keep pushing
    // until the queue rejects one.
    let mut saw_full = false;
    for i in 0..10 {
        if let Err(err) = handle
            .load(format!("l{i}"), "m".into(), 4096, tx.clone())
            .await
        {
            assert_eq!(err, DispatchError::QueueFull);
            saw_full = true;
            break;
        }
    }
    assert!(saw_full, "expected the bounded queue to fill");
}

#[tokio::test]
async fn dropping_a_temporary_clone_does_not_cancel_work() {
    let engine = MockEngine::new(std::iter::repeat_n("x", 6)).slow(Duration::from_millis(10));
    let handle = RunnerHandle::spawn(Box::new(engine), 8);
    let (gen_tx, mut gen_rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "m".into(), 4096, gen_tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut gen_rx, "m").await;

    handle
        .generate("gen-1".into(), request(), gen_tx)
        .await
        .unwrap();
    wait_gen_started(&mut gen_rx).await;

    // The Android service ticker clones a status snapshot every second and
    // drops it again: that must never touch in-flight work.
    let snapshot = handle.clone();
    drop(snapshot);

    assert!(matches!(
        gen_terminal(&mut gen_rx).await,
        gen_event::Event::Finished(_)
    ));
}

#[tokio::test]
async fn dropping_the_last_handle_cancels_running_work() {
    let engine = MockEngine::new(std::iter::repeat_n("x", 50)).slow(Duration::from_millis(10));
    let handle = RunnerHandle::spawn(Box::new(engine), 8);
    let (gen_tx, mut gen_rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "m".into(), 4096, gen_tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut gen_rx, "m").await;

    handle
        .generate("gen-1".into(), request(), gen_tx)
        .await
        .unwrap();
    wait_gen_started(&mut gen_rx).await;

    // The very last handle going away means the session ended: the
    // runner must not keep decoding for nobody.
    drop(handle);

    assert!(matches!(
        gen_terminal(&mut gen_rx).await,
        gen_event::Event::Error(_)
    ));
}

// ------------------------------------------------------------------
// Switch state machine
// ------------------------------------------------------------------

fn switch_request(model: &str, policy: BusyPolicy) -> SwitchRequest {
    SwitchRequest {
        model_id: model.into(),
        on_busy: policy as i32,
        auto_sync: false,
        n_ctx: 0,
    }
}

async fn recv_frame(rx: &mut mpsc::Receiver<WorkerMessage>) -> WorkerMessage {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for a frame")
        .expect("runner channel closed")
}

async fn wait_model_ready(rx: &mut mpsc::Receiver<WorkerMessage>, model: &str) {
    loop {
        if let Some(worker_message::Body::ModelState(state)) = recv_frame(rx).await.body
            && state.model_id == model
            && state.state == RuntimeState::Ready as i32
        {
            return;
        }
    }
}

async fn wait_gen_started(rx: &mut mpsc::Receiver<WorkerMessage>) {
    loop {
        if let Some(worker_message::Body::GenEvent(event)) = recv_frame(rx).await.body
            && matches!(event.event, Some(gen_event::Event::Started(_)))
        {
            return;
        }
    }
}

/// Collect switch events up to the terminal phase.
async fn switch_outcome(
    rx: &mut mpsc::Receiver<WorkerMessage>,
    request_id: &str,
) -> (Vec<SwitchPhase>, String) {
    let mut phases = Vec::new();
    loop {
        let frame = recv_frame(rx).await;
        if frame.request_id != request_id {
            continue;
        }
        if let Some(worker_message::Body::SwitchEvent(event)) = frame.body {
            let phase = SwitchPhase::try_from(event.phase).expect("known phase");
            phases.push(phase);
            if phase == SwitchPhase::Ready || phase == SwitchPhase::Failed {
                return (phases, event.error);
            }
        }
    }
}

/// Wait for the terminal generation event.
async fn gen_terminal(rx: &mut mpsc::Receiver<WorkerMessage>) -> gen_event::Event {
    loop {
        if let Some(worker_message::Body::GenEvent(event)) = recv_frame(rx).await.body
            && let Some(event) = event.event
        {
            match event {
                gen_event::Event::Finished(_) | gen_event::Event::Error(_) => return event,
                _ => {}
            }
        }
    }
}

async fn wait_until(handle: &RunnerHandle, pred: impl Fn(&RunnerStatus) -> bool) {
    for _ in 0..400 {
        if pred(&handle.status()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition not reached; status = {:?}", handle.status());
}

/// The terminal event is sent before the runner publishes its final
/// status, so status assertions must wait for the switch counter to drop.
async fn wait_switch_done(handle: &RunnerHandle) {
    for _ in 0..400 {
        if !handle.is_switching() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("switch did not finish");
}

#[tokio::test]
async fn switch_swaps_model_and_reports_phases() {
    let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 8);
    let (tx, mut rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut rx, "a").await;

    handle
        .switch("sw-1".into(), switch_request("b", BusyPolicy::Drain), tx)
        .await
        .unwrap();

    let (phases, error) = switch_outcome(&mut rx, "sw-1").await;
    assert_eq!(
        phases,
        [
            SwitchPhase::Draining,
            SwitchPhase::Unloading,
            SwitchPhase::Loading,
            SwitchPhase::Warmup,
            SwitchPhase::Ready,
        ]
    );
    assert!(error.is_empty());
    wait_switch_done(&handle).await;
    assert_eq!(handle.status().active_model.as_deref(), Some("b"));
    assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
    assert!(!handle.is_switching());
}

#[tokio::test]
async fn switch_uses_the_requested_context_and_keeps_the_current_one_by_default() {
    let engine = MockEngine::default();
    let last_load = engine.last_load.clone();
    let handle = RunnerHandle::spawn(Box::new(engine), 8);
    let (tx, mut rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut rx, "a").await;
    assert_eq!(last_load.lock().unwrap().n_ctx, 4096);

    // An explicit context wins.
    let mut request = switch_request("b", BusyPolicy::Drain);
    request.n_ctx = 2048;
    handle
        .switch("sw-1".into(), request, tx.clone())
        .await
        .unwrap();
    switch_outcome(&mut rx, "sw-1").await;
    wait_switch_done(&handle).await;
    assert_eq!(last_load.lock().unwrap().n_ctx, 2048);

    // 0 keeps the context of the model being replaced.
    handle
        .switch("sw-2".into(), switch_request("c", BusyPolicy::Drain), tx)
        .await
        .unwrap();
    switch_outcome(&mut rx, "sw-2").await;
    wait_switch_done(&handle).await;
    assert_eq!(last_load.lock().unwrap().n_ctx, 2048);
}

#[tokio::test]
async fn load_options_reach_the_engine() {
    let engine = MockEngine::default();
    let last_load = engine.last_load.clone();
    let handle = RunnerHandle::spawn(Box::new(engine), 4);
    let (tx, mut rx) = mpsc::channel(32);
    let options = LoadConfig {
        n_ctx: 2048,
        n_threads: 3,
        n_gpu_layers: 12,
        kv_type: bicycle_protocol::config::KvType::Q4_0,
        use_mmap: true,
        use_mlock: true,
    };
    handle
        .load_with_options("l1".into(), "m".into(), options.clone(), tx)
        .await
        .unwrap();
    wait_model_ready(&mut rx, "m").await;
    assert_eq!(*last_load.lock().unwrap(), options);
}

#[tokio::test]
async fn switch_to_active_model_is_noop() {
    let handle = RunnerHandle::spawn(Box::new(MockEngine::default()), 8);
    let (tx, mut rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut rx, "a").await;

    handle
        .switch("sw-1".into(), switch_request("a", BusyPolicy::Drain), tx)
        .await
        .unwrap();
    let (phases, _) = switch_outcome(&mut rx, "sw-1").await;
    assert_eq!(phases, [SwitchPhase::Ready]);
    wait_switch_done(&handle).await;
    assert_eq!(handle.status().active_model.as_deref(), Some("a"));
}

#[tokio::test]
async fn failed_load_rolls_back_previous_model() {
    let handle = RunnerHandle::spawn(Box::new(MockEngine::default().failing_load("bad")), 8);
    let (tx, mut rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut rx, "a").await;

    handle
        .switch("sw-1".into(), switch_request("bad", BusyPolicy::Drain), tx)
        .await
        .unwrap();
    let (phases, error) = switch_outcome(&mut rx, "sw-1").await;
    assert_eq!(
        phases,
        [
            SwitchPhase::Draining,
            SwitchPhase::Unloading,
            SwitchPhase::Loading,
            SwitchPhase::Failed,
        ]
    );
    assert!(error.contains("rolled back to a"), "error = {error:?}");
    wait_switch_done(&handle).await;
    assert_eq!(handle.status().active_model.as_deref(), Some("a"));
    assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
}

#[tokio::test]
async fn failed_warmup_rolls_back_previous_model() {
    let handle = RunnerHandle::spawn(Box::new(MockEngine::default().failing_warmup()), 8);
    let (tx, mut rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut rx, "a").await;

    handle
        .switch("sw-1".into(), switch_request("b", BusyPolicy::Drain), tx)
        .await
        .unwrap();
    let (phases, error) = switch_outcome(&mut rx, "sw-1").await;
    assert_eq!(
        phases,
        [
            SwitchPhase::Draining,
            SwitchPhase::Unloading,
            SwitchPhase::Loading,
            SwitchPhase::Warmup,
            SwitchPhase::Failed,
        ]
    );
    assert!(error.contains("warmup failed"), "error = {error:?}");
    wait_switch_done(&handle).await;
    assert_eq!(handle.status().active_model.as_deref(), Some("a"));
    assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
}

#[tokio::test]
async fn cancel_policy_aborts_running_generation() {
    let engine = MockEngine::new(std::iter::repeat_n("x", 20)).slow(Duration::from_millis(20));
    let handle = RunnerHandle::spawn(Box::new(engine), 8);
    let (gen_tx, mut gen_rx) = mpsc::channel(64);
    let (sw_tx, mut sw_rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut gen_rx, "a").await;

    handle
        .generate(
            "gen-1".into(),
            GenerateRequest {
                model_id: "a".into(),
                ..Default::default()
            },
            gen_tx,
        )
        .await
        .unwrap();
    wait_gen_started(&mut gen_rx).await;

    handle
        .switch(
            "sw-1".into(),
            switch_request("b", BusyPolicy::Cancel),
            sw_tx,
        )
        .await
        .unwrap();
    let (phases, _) = switch_outcome(&mut sw_rx, "sw-1").await;
    assert_eq!(phases.last(), Some(&SwitchPhase::Ready));

    assert!(matches!(
        gen_terminal(&mut gen_rx).await,
        gen_event::Event::Error(_)
    ));
}

#[tokio::test]
async fn drain_timeout_force_cancels_generation() {
    let engine = MockEngine::new(std::iter::repeat_n("x", 50)).slow(Duration::from_millis(20));
    let handle = RunnerHandle::spawn(Box::new(engine), 8);
    let (gen_tx, mut gen_rx) = mpsc::channel(64);
    let (sw_tx, mut sw_rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut gen_rx, "a").await;

    handle
        .generate(
            "gen-1".into(),
            GenerateRequest {
                model_id: "a".into(),
                ..Default::default()
            },
            gen_tx,
        )
        .await
        .unwrap();
    wait_gen_started(&mut gen_rx).await;

    handle
        .switch_with_timeout(
            "sw-1".into(),
            switch_request("b", BusyPolicy::Drain),
            sw_tx,
            Duration::from_millis(50),
        )
        .await
        .unwrap();
    let (phases, _) = switch_outcome(&mut sw_rx, "sw-1").await;
    assert_eq!(phases.last(), Some(&SwitchPhase::Ready));
    assert!(matches!(
        gen_terminal(&mut gen_rx).await,
        gen_event::Event::Error(_)
    ));
}

#[tokio::test]
async fn queue_policy_lets_generation_finish() {
    let engine = MockEngine::new(std::iter::repeat_n("x", 5)).slow(Duration::from_millis(20));
    let handle = RunnerHandle::spawn(Box::new(engine), 8);
    let (gen_tx, mut gen_rx) = mpsc::channel(64);
    let (sw_tx, mut sw_rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut gen_rx, "a").await;

    handle
        .generate(
            "gen-1".into(),
            GenerateRequest {
                model_id: "a".into(),
                ..Default::default()
            },
            gen_tx,
        )
        .await
        .unwrap();
    wait_gen_started(&mut gen_rx).await;

    handle
        .switch("sw-1".into(), switch_request("b", BusyPolicy::Queue), sw_tx)
        .await
        .unwrap();
    let (phases, _) = switch_outcome(&mut sw_rx, "sw-1").await;
    assert_eq!(phases.last(), Some(&SwitchPhase::Ready));
    assert!(matches!(
        gen_terminal(&mut gen_rx).await,
        gen_event::Event::Finished(_)
    ));
}

#[tokio::test]
async fn stop_cancels_queued_generation() {
    let engine = MockEngine::new(std::iter::repeat_n("x", 5)).slow(Duration::from_millis(20));
    let handle = RunnerHandle::spawn(Box::new(engine), 8);
    let (gen_tx, mut gen_rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, gen_tx.clone())
        .await
        .unwrap();
    wait_model_ready(&mut gen_rx, "a").await;

    let request = || GenerateRequest {
        model_id: "a".into(),
        ..Default::default()
    };
    handle
        .generate("gen-1".into(), request(), gen_tx.clone())
        .await
        .unwrap();
    wait_gen_started(&mut gen_rx).await;
    // Queued behind gen-1, then cancelled before it starts.
    handle
        .generate("gen-2".into(), request(), gen_tx)
        .await
        .unwrap();
    handle.stop("gen-2");

    assert!(matches!(
        gen_terminal(&mut gen_rx).await,
        gen_event::Event::Finished(_)
    ));
    match gen_terminal(&mut gen_rx).await {
        gen_event::Event::Error(err) => {
            assert_eq!(err.code, ErrorCode::Cancelled as i32);
        }
        other => panic!("expected cancellation, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_cancels_switch_and_rolls_back() {
    let handle = RunnerHandle::spawn(
        Box::new(MockEngine::default().slow_load(Duration::from_millis(200))),
        8,
    );
    let (gen_tx, mut gen_rx) = mpsc::channel(64);
    let (sw_tx, mut sw_rx) = mpsc::channel(64);
    handle
        .load("load-a".into(), "a".into(), 4096, gen_tx)
        .await
        .unwrap();
    wait_model_ready(&mut gen_rx, "a").await;

    handle
        .switch("sw-1".into(), switch_request("b", BusyPolicy::Drain), sw_tx)
        .await
        .unwrap();
    assert!(handle.is_switching());
    wait_until(&handle, |status| {
        status.switch_phase == Some(SwitchPhase::Loading)
    })
    .await;
    handle.stop("sw-1");

    let (phases, error) = switch_outcome(&mut sw_rx, "sw-1").await;
    assert_eq!(phases.last(), Some(&SwitchPhase::Failed));
    assert!(error.contains("cancelled"), "error = {error:?}");
    wait_switch_done(&handle).await;
    assert_eq!(handle.status().active_model.as_deref(), Some("a"));
    assert_eq!(handle.status().lifecycle, Lifecycle::Ready);
}
