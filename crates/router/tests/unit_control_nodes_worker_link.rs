//! Unit tests extracted from `src/` module `control::nodes::worker_link`.
//! Source module: `control::nodes::worker_link`

use bicycle_protocol::v1::Capabilities;
use bicycle_protocol::v1::FinishReason;
use bicycle_protocol::v1::GenEvent;
use bicycle_protocol::v1::GenFinished;
use bicycle_protocol::v1::Token;
use bicycle_protocol::v1::{DeviceStatus, Hello, WorkerMessage, gen_event, worker_message};
use bicycle_router::control::nodes::worker_link::failure_key;
use bicycle_router::control::nodes::worker_link::merge_hello;
use bicycle_router::control::nodes::worker_link::*;
use bicycle_router::control::nodes::worker_link::{ReportedDevice, WorkerHandle};
use bicycle_router::control::registry::DeviceEntry;
use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[test]
fn terminal_frames() {
    let finished = WorkerMessage::event(
        "r1",
        2,
        worker_message::Body::GenEvent(GenEvent {
            event: Some(gen_event::Event::Finished(GenFinished {
                prompt_tokens: 3,
                completion_tokens: 2,
                ttft_ms: 1.0,
                decode_ms: 2.0,
                finish_reason: FinishReason::Stop as i32,
            })),
        }),
    );
    assert!(is_terminal(&finished));

    let token = WorkerMessage::event(
        "r1",
        1,
        worker_message::Body::GenEvent(GenEvent {
            event: Some(gen_event::Event::Token(Token {
                token_id: 7,
                text: "hi".into(),
            })),
        }),
    );
    assert!(!is_terminal(&token));
}

#[test]
fn reported_device_fills_an_entry_and_keeps_old_values() {
    let hello = Hello {
        client_name: "Pixel 8".into(),
        caps: Some(Capabilities {
            platform: "android".into(),
            os_version: "Android 14 (SDK 34)".into(),
            device_model: "Pixel 8".into(),
            app_version: "0.1.0 (1)".into(),
            default_model: "qwen2.5-7b".into(),
            ..Capabilities::default()
        }),
        ..Hello::default()
    };
    let mut entry = DeviceEntry {
        id: "phone-1".into(),
        name: String::new(),
        fingerprint: String::new(),
        token: "secret".into(),
        platform: Some("android".into()),
        model: None,
        os_version: None,
        app_version: None,
        default_model: None,
        last_addr: None,
        last_seen: None,
        name_locked: false,
    };
    ReportedDevice::from_hello(&hello).apply_to(&mut entry);
    assert_eq!(entry.platform.as_deref(), Some("android"));
    assert_eq!(entry.model.as_deref(), Some("Pixel 8"));
    assert_eq!(entry.os_version.as_deref(), Some("Android 14 (SDK 34)"));
    assert_eq!(entry.app_version.as_deref(), Some("0.1.0 (1)"));
    assert_eq!(entry.default_model.as_deref(), Some("qwen2.5-7b"));

    // A Hello without caps must not erase what the router already knows.
    let bare = Hello {
        client_name: "Pixel 8".into(),
        ..Hello::default()
    };
    ReportedDevice::from_hello(&bare).apply_to(&mut entry);
    assert_eq!(entry.model.as_deref(), Some("Pixel 8"));
    assert_eq!(entry.os_version.as_deref(), Some("Android 14 (SDK 34)"));
    assert_eq!(entry.default_model.as_deref(), Some("qwen2.5-7b"));
}

#[test]
fn hello_keeps_a_name_set_from_the_pc_console() {
    let hello = Hello {
        client_name: "Phone name".into(),
        caps: Some(Capabilities {
            platform: "android".into(),
            ..Capabilities::default()
        }),
        ..Hello::default()
    };
    let mut entry = DeviceEntry {
        id: "phone-1".into(),
        name: "My Phone".into(),
        fingerprint: String::new(),
        token: "secret".into(),
        platform: None,
        model: None,
        os_version: None,
        app_version: None,
        default_model: None,
        last_addr: None,
        last_seen: None,
        name_locked: true,
    };
    merge_hello(&mut entry, &hello, None);
    assert_eq!(entry.name, "My Phone", "a PC-side rename wins");
    assert_eq!(entry.platform.as_deref(), Some("android"));
    assert!(entry.last_seen.is_some());
    assert!(entry.last_addr.is_none());

    // Without the lock the worker's name is adopted again.
    entry.name_locked = false;
    merge_hello(
        &mut entry,
        &hello,
        Some("192.168.1.20:54321".parse().unwrap()),
    );
    assert_eq!(entry.name, "Phone name");
    assert_eq!(entry.last_addr.as_deref(), Some("192.168.1.20:54321"));
}

#[tokio::test]
async fn a_replaced_connection_is_cancelled() {
    let connections = ConnectionManager::new();
    let handle = |tx, cancel| WorkerHandle {
        tx,
        status: DeviceStatus::default(),
        supports_embeddings: false,
        last_seen: Instant::now(),
        pending: HashMap::new(),
        connection_id: 0,
        cancel,
    };

    let first_cancel = CancellationToken::new();
    let (first_tx, _first_rx) = mpsc::channel(1);
    connections
        .register("phone".into(), handle(first_tx, first_cancel.clone()))
        .await;
    assert!(!first_cancel.is_cancelled());

    let (second_tx, _second_rx) = mpsc::channel(1);
    connections
        .register("phone".into(), handle(second_tx, CancellationToken::new()))
        .await;
    assert!(
        first_cancel.is_cancelled(),
        "the replaced read loop must stop mutating shared state"
    );
}

#[tokio::test]
async fn a_replaced_connection_cannot_unregister_its_successor() {
    let connections = ConnectionManager::new();
    let handle = |tx| WorkerHandle {
        tx,
        status: DeviceStatus::default(),
        supports_embeddings: false,
        last_seen: Instant::now(),
        pending: HashMap::new(),
        connection_id: 0,
        cancel: CancellationToken::new(),
    };

    let (first_tx, _first_rx) = mpsc::channel(1);
    let first = connections.register("phone".into(), handle(first_tx)).await;
    let (second_tx, _second_rx) = mpsc::channel(1);
    let second = connections
        .register("phone".into(), handle(second_tx))
        .await;
    assert_ne!(first, second);

    // The old read loop ending must leave the live connection alone.
    assert!(!connections.unregister_current("phone", first).await);
    assert!(connections.is_online("phone").await);

    assert!(connections.unregister_current("phone", second).await);
    assert!(!connections.is_online("phone").await);
}

#[test]
fn replay_cache_rejects_duplicates_and_expires() {
    let ttl = Duration::from_secs(10);
    let mut cache = ReplayCache::new(ttl, 2);
    let now = Instant::now();

    assert!(cache.check("d1", b"a", now));
    assert!(!cache.check("d1", b"a", now), "same nonce is a replay");
    assert!(cache.check("d1", b"b", now));
    // Other devices are independent.
    assert!(cache.check("d2", b"a", now));
    // Capacity is bounded: the oldest nonce is forgotten...
    assert!(cache.check("d1", b"c", now));
    assert!(cache.check("d1", b"a", now));
    // ...but age always wins.
    assert!(cache.check("d1", b"c", now + ttl + Duration::from_secs(1)));
}

#[test]
fn replay_cache_stays_bounded_across_devices() {
    let mut cache = ReplayCache::new(Duration::from_secs(60), 2);
    let now = Instant::now();
    for i in 0..(MAX_TRACKED_DEVICES + 10) {
        assert!(cache.check(&format!("d{i}"), b"n", now));
    }
    assert!(cache.seen.len() <= MAX_TRACKED_DEVICES);
}

#[test]
fn failure_keys_are_per_peer() {
    let a: SocketAddr = "192.168.1.10:5000".parse().unwrap();
    let b: SocketAddr = "192.168.1.20:5000".parse().unwrap();
    assert_ne!(failure_key("phone", Some(a)), failure_key("phone", Some(b)));
    assert_eq!(failure_key("phone", Some(a)), failure_key("phone", Some(a)));
    assert_eq!(failure_key("phone", None), "phone");
}
