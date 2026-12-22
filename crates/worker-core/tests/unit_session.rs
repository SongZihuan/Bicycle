//! Unit tests extracted from `src/` module `session`.
//! Source module: `session`

use bicycle_protocol::v1::ErrorCode;
use bicycle_protocol::{
    v1::{Backend, DeviceStatus, WorkerMessage, worker_message},
    version::PROTOCOL_VERSION,
};
use bicycle_worker_core::session::is_permanent;
use bicycle_worker_core::session::jittered;
use bicycle_worker_core::session::*;
use bicycle_worker_core::{engine::Engine, store::ModelStore};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn facts(battery_percent: u32, temp_c: f32) -> DeviceFacts {
    DeviceFacts {
        battery_percent,
        temp_c,
        ..DeviceFacts::default()
    }
}

fn next_status(rx: &mut mpsc::Receiver<WorkerMessage>) -> Option<DeviceStatus> {
    match rx.try_recv() {
        Ok(frame) => match frame.body {
            Some(worker_message::Body::Status(status)) => Some(status),
            other => panic!("expected a status frame, got {other:?}"),
        },
        Err(_) => None,
    }
}

#[test]
fn device_facts_only_matter_when_the_change_is_significant() {
    let base = DeviceFacts {
        battery_percent: 80,
        temp_c: 35.0,
        ram_free_bytes: 1 << 30,
        disk_free_bytes: 2 << 30,
    };
    // Small wobbles are ignored.
    assert!(!base.differs_significantly(&DeviceFacts {
        battery_percent: 79,
        ..base
    }));
    assert!(!base.differs_significantly(&DeviceFacts {
        temp_c: 35.5,
        ..base
    }));
    // Big enough changes are reported.
    assert!(base.differs_significantly(&DeviceFacts {
        battery_percent: 78,
        ..base
    }));
    assert!(base.differs_significantly(&DeviceFacts {
        temp_c: 37.0,
        ..base
    }));
    assert!(base.differs_significantly(&DeviceFacts {
        ram_free_bytes: 1 << 31,
        ..base
    }));
    // Threshold crossings are significant and urgent.
    let low = DeviceFacts {
        battery_percent: 19,
        ..base
    };
    assert!(base.differs_significantly(&low));
    assert!(base.crosses_health_threshold(&low));
    let hot = DeviceFacts {
        temp_c: 46.0,
        ..base
    };
    assert!(base.differs_significantly(&hot));
    assert!(base.crosses_health_threshold(&hot));
    // Crossing back is urgent too: the router may schedule again.
    assert!(hot.crosses_health_threshold(&base));
    // Staying on the same side of a limit is not.
    assert!(!base.crosses_health_threshold(&DeviceFacts {
        temp_c: 36.0,
        ..base
    }));
}

#[tokio::test]
async fn status_frames_follow_changes_not_a_clock() {
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
    config.battery_percent = 80;
    config.temp_c = 35.0;
    let mut session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    session.link.connected();
    let status = session.device_status_handle();

    // Same values as the start config: nothing to say.
    status.update_facts(facts(80, 35.0));
    assert!(next_status(&mut session.commands_rx).is_none());

    // A one-percent wobble is below the reporting threshold.
    status.update_facts(facts(79, 35.0));
    assert!(next_status(&mut session.commands_rx).is_none());

    // Crossing into low battery is significant and urgent: pushed now.
    status.update_facts(facts(19, 35.0));
    let pushed = next_status(&mut session.commands_rx).expect("threshold crossing pushed");
    assert_eq!(pushed.battery_percent, 19);

    // A small change right after is throttled...
    status.update_facts(facts(15, 35.0));
    assert!(next_status(&mut session.commands_rx).is_none());
    // ...but an explicit publish sends the latest snapshot...
    status.publish();
    let pushed = next_status(&mut session.commands_rx).expect("explicit publish");
    assert_eq!(pushed.battery_percent, 15);
    // ...and an identical snapshot is never sent twice.
    status.publish();
    assert!(next_status(&mut session.commands_rx).is_none());
}

#[test]
fn issued_device_token_is_adopted_and_persisted() {
    let dir = std::env::temp_dir().join(format!("bicycle-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
    config.device_token_file = Some(dir.join("nested/device_token"));
    config.pairing_secret = "spent-secret".into();

    let mut session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    session.adopt_issued_token("deadbeef");
    // A reconnect in the same process must use the issued token, not the
    // pairing secret that the router already rotated away.
    assert_eq!(session.config.device_token, "deadbeef");
    assert!(session.config.pairing_secret.is_empty());
    let saved = std::fs::read_to_string(dir.join("nested/device_token")).unwrap();
    assert_eq!(saved, "deadbeef");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn permanent_errors_stop_the_reconnect_loop() {
    assert!(is_permanent(&SessionError::Config("bad endpoint".into())));
    assert!(is_permanent(&SessionError::Status(
        tonic::Status::unauthenticated("invalid device token"),
    )));
    assert!(is_permanent(&SessionError::Status(
        tonic::Status::failed_precondition("protocol version mismatch"),
    )));
    // The same status received during the handshake must also be permanent.
    assert!(is_permanent(&SessionError::Status(
        tonic::Status::unauthenticated("bad token during hello"),
    )));
    assert!(is_permanent(&SessionError::ProtocolMismatch {
        router_version: 99,
        worker_version: PROTOCOL_VERSION,
    }));
    // Transient failures keep retrying.
    assert!(!is_permanent(&SessionError::Status(
        tonic::Status::unavailable("router restarting"),
    )));
    assert!(!is_permanent(&SessionError::Disconnected));
}

#[test]
fn sync_controller_cancels_the_active_download() {
    let cancels = Arc::new(Mutex::new(HashMap::new()));
    let syncing = Arc::new(Mutex::new(Some("m1".to_owned())));
    let token = CancellationToken::new();
    cancels
        .lock()
        .unwrap()
        .insert("req-1".into(), token.clone());
    let controller = SyncController { cancels, syncing };

    assert_eq!(controller.cancel_active().as_deref(), Some("m1"));
    assert!(token.is_cancelled());
}

fn store_with_model(name: &str, active: Option<&str>) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bicycle-default-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut store = ModelStore::open(dir.clone(), 1 << 30).unwrap();
    store.begin_sync("m1", 10, 1).unwrap();
    store.finish_sync("m1", 1).unwrap();
    if let Some(id) = active {
        store.set_active(Some(id)).unwrap();
    }
    store.save().unwrap();
    dir
}

#[test]
fn capabilities_report_the_persisted_default_model() {
    let dir = store_with_model("report", Some("m1"));
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
    config.model_dir = dir.clone();
    let session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    assert_eq!(session.capabilities().default_model, "m1");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_app_default_model_wins_over_the_store() {
    let dir = store_with_model("precedence", Some("m1"));
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
    config.model_dir = dir.clone();
    config.default_model = "chosen-in-app".into();
    let session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    assert_eq!(session.capabilities().default_model, "chosen-in-app");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_load_target_becomes_the_default_model() {
    let dir = store_with_model("remember", None);
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
    config.model_dir = dir.clone();
    let session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    assert_eq!(session.capabilities().default_model, "");

    // Only models present on disk are remembered.
    session.remember_default_model("missing");
    assert_eq!(session.capabilities().default_model, "");
    session.remember_default_model("m1");
    assert_eq!(session.capabilities().default_model, "m1");
    // The choice survives a restart: it is persisted in state.json.
    let reopened = ModelStore::open(dir.clone(), 1 << 30).unwrap();
    assert_eq!(reopened.active_model(), Some("m1"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn link_status_tracks_failures_and_resets_on_connect() {
    let link = LinkStatus::default();
    assert_eq!(link.snapshot(), LinkSnapshot::default());

    link.failed("connect refused");
    link.failed("timeout");
    let snapshot = link.snapshot();
    assert!(!snapshot.online);
    assert_eq!(snapshot.failed_attempts, 2);
    assert_eq!(snapshot.last_error, "timeout");

    link.retry_scheduled(Duration::from_secs(5));
    assert!(link.snapshot().retry_at_unix_ms > 0);

    link.connected();
    let snapshot = link.snapshot();
    assert!(snapshot.online);
    assert_eq!(snapshot.failed_attempts, 0);
    assert!(snapshot.last_error.is_empty());
    assert_eq!(snapshot.retry_at_unix_ms, 0, "a retry deadline is cleared");

    link.disconnected();
    assert!(!link.is_online());
    assert_eq!(
        link.snapshot().failed_attempts,
        0,
        "a drop is not a failed attempt until the next connect fails"
    );
}

#[tokio::test]
async fn a_failed_connect_is_reported_in_the_link_status() {
    // Port 1 on loopback refuses connections immediately.
    let config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "token", "Pixel");
    let session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    let link = session.link_status();
    assert!(session.run().await.is_err());

    let snapshot = link.snapshot();
    assert!(!snapshot.online);
    assert_eq!(snapshot.failed_attempts, 1);
    assert!(
        !snapshot.last_error.is_empty(),
        "the reason is kept for the UI"
    );
}

#[test]
fn reconnect_jitter_stays_within_twenty_percent() {
    for _ in 0..100 {
        let delay = jittered(Duration::from_secs(10));
        assert!(delay >= Duration::from_secs(8), "{delay:?}");
        assert!(delay <= Duration::from_secs(12), "{delay:?}");
    }
    // Zero stays zero (no panic on the empty-duration edge).
    assert_eq!(jittered(Duration::ZERO), Duration::ZERO);
}

#[test]
fn capabilities_carry_device_profile_and_limits() {
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel 8");
    config.device = DeviceProfile {
        platform: "android".into(),
        os_version: "Android 14 (SDK 34)".into(),
        device_model: "Pixel 8".into(),
        manufacturer: "Google".into(),
        app_version: "0.1.0 (1)".into(),
        cpu_abi: "arm64-v8a".into(),
    };
    config.ram_free_bytes = 1 << 30;
    config.disk_free_bytes = 2 << 30;
    config.backend = Backend::Vulkan;
    config.max_context = 8192;
    config.llama_cpp_build = "b6000".into();
    config.installed_models = vec!["qwen".into()];

    let session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    let caps = session.capabilities();
    assert_eq!(caps.platform, "android");
    assert_eq!(caps.os_version, "Android 14 (SDK 34)");
    assert_eq!(caps.device_model, "Pixel 8");
    assert_eq!(caps.manufacturer, "Google");
    assert_eq!(caps.app_version, "0.1.0 (1)");
    assert_eq!(caps.cpu_abi, "arm64-v8a");
    assert_eq!(caps.ram_free_bytes, 1 << 30);
    assert_eq!(caps.disk_free_bytes, 2 << 30);
    assert_eq!(caps.backend, Backend::Vulkan as i32);
    assert_eq!(caps.max_context, 8192);
    assert_eq!(caps.llama_cpp_build, "b6000");
    assert_eq!(caps.installed_models, vec!["qwen".to_string()]);
}

#[tokio::test]
async fn local_delete_removes_files_record_and_installed_entry() {
    let dir = store_with_model("local-delete", None);
    std::fs::create_dir_all(dir.join("m1")).unwrap();
    std::fs::write(dir.join("m1").join("model.gguf"), b"weights").unwrap();
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
    config.model_dir = dir.clone();
    let mut session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    let admin = session.model_admin();
    assert_eq!(
        session.device_status().installed_models,
        vec!["m1".to_string()]
    );

    admin.delete_model("m1").await.unwrap();
    assert!(!dir.join("m1").exists());
    let reopened = ModelStore::open(dir.clone(), 1 << 30).unwrap();
    assert!(reopened.get("m1").is_none());
    assert!(session.device_status().installed_models.is_empty());

    // The UI mirrors the new installed list to the router when online.
    session.link.connected();
    admin.publish_status();
    let frame = session.commands_rx.try_recv().unwrap();
    assert!(matches!(
        frame.body,
        Some(worker_message::Body::Status(status)) if status.installed_models.is_empty()
    ));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn local_delete_refuses_invalid_active_and_syncing_models() {
    let dir = store_with_model("local-delete-refuse", None);
    std::fs::create_dir_all(dir.join("m1")).unwrap();
    let mut config = SessionConfig::new("http://127.0.0.1:1", "phone-1", "", "Pixel");
    config.model_dir = dir.clone();
    let session = Session::new(
        config,
        Box::new(bicycle_worker_core::engine::MockEngine::default()),
    );
    let admin = session.model_admin();

    assert_eq!(
        admin.delete_model("../escape").await,
        Err(DeleteModelError::InvalidId)
    );
    assert_eq!(DeleteModelError::InvalidId.code(), ErrorCode::Protocol);
    assert!(!DeleteModelError::InvalidId.retryable());
    assert!(dir.join("m1").exists());

    *admin.syncing.lock().unwrap() = Some("m1".into());
    assert_eq!(
        admin.delete_model("m1").await,
        Err(DeleteModelError::Syncing)
    );
    assert_eq!(DeleteModelError::Syncing.code(), ErrorCode::SyncFailed);
    assert!(DeleteModelError::Syncing.retryable());
    *admin.syncing.lock().unwrap() = None;

    // Load m1 so the runner reports it as active: deletion must refuse.
    let (events, _rx) = mpsc::channel(8);
    session
        .runner
        .load("r1".into(), "m1".into(), 512, events)
        .await
        .unwrap();
    for _ in 0..100 {
        if session.runner.status().active_model.as_deref() == Some("m1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.runner.status().active_model.as_deref(), Some("m1"));
    assert_eq!(
        admin.delete_model("m1").await,
        Err(DeleteModelError::Active)
    );
    assert_eq!(DeleteModelError::Active.code(), ErrorCode::ModelSwitching);
    assert!(!DeleteModelError::Active.retryable());
    assert!(dir.join("m1").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn offline_delete_clears_files_and_record() {
    let dir = store_with_model("offline-delete", Some("m1"));
    std::fs::create_dir_all(dir.join("m1")).unwrap();
    std::fs::write(dir.join("m1").join("model.gguf"), b"weights").unwrap();
    // A stale Syncing record left by a killed process is removable offline.
    let mut store = ModelStore::open(dir.clone(), 1 << 30).unwrap();
    store.begin_sync("m2", 10, 2).unwrap();
    store.save().unwrap();
    std::fs::create_dir_all(dir.join("m2")).unwrap();
    std::fs::write(dir.join("m2").join("w.gguf.part"), b"part").unwrap();

    delete_model_from_disk(dir.clone(), "m1").await.unwrap();
    delete_model_from_disk(dir.clone(), "m2").await.unwrap();
    assert!(!dir.join("m1").exists());
    assert!(!dir.join("m2").exists());
    let reopened = ModelStore::open(dir.clone(), 1 << 30).unwrap();
    assert!(reopened.get("m1").is_none());
    assert!(reopened.get("m2").is_none());
    assert_eq!(reopened.active_model(), None);

    assert_eq!(
        delete_model_from_disk(dir.clone(), "../escape").await,
        Err(DeleteModelError::InvalidId)
    );
    assert_eq!(
        delete_model_from_disk(PathBuf::new(), "m1").await,
        Err(DeleteModelError::NoStore)
    );
    let _ = std::fs::remove_dir_all(dir);
}
