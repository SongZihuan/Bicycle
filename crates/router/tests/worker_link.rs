//! Loopback test of the worker gRPC link: handshake, status, heartbeat and
//! disconnect handling.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bicycle_protocol::v1::{
    Backend, Capabilities, DeviceStatus, Hello, WorkerMessage, router_client::RouterClient,
    router_message, worker_message,
};
use bicycle_router::{
    pairing::PairingManager, registry::DeviceRegistry, scheduler::Scheduler,
    worker_link::WorkerLink,
};
use tokio::sync::Mutex;
use tokio_stream::wrappers::TcpListenerStream;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-link-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn wait_for(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within 2s");
}

#[tokio::test]
async fn handshake_status_heartbeat_disconnect() {
    let dir = temp_dir("handshake");
    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(Mutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing, registry.clone(), scheduler.clone());
    let connections = link.connections.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = RouterClient::new(channel);

    let (tx, rx) = tokio::sync::mpsc::channel(8);

    // Wrong credential is rejected. The hello is queued on the stream before
    // the call starts: the server reads it before answering with headers.
    tx.send(WorkerMessage::session(worker_message::Body::Hello(Hello {
        device_id: "phone-1".into(),
        client_name: "Pixel".into(),
        protocol_version: bicycle_protocol::version::PROTOCOL_VERSION,
        client_nonce: vec![1],
        pairing_secret: String::new(),
        device_token: "wrong".into(),
        caps: None,
    })))
    .await
    .unwrap();
    assert!(
        client
            .connect(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .is_err()
    );

    // A fresh stream with the pairing secret completes the handshake and is
    // issued a per-device token.
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(WorkerMessage::session(worker_message::Body::Hello(Hello {
        device_id: "phone-1".into(),
        client_name: "Pixel".into(),
        protocol_version: bicycle_protocol::version::PROTOCOL_VERSION,
        client_nonce: vec![2],
        pairing_secret,
        device_token: String::new(),
        caps: Some(Capabilities {
            platform: "android".into(),
            os_version: "Android 14 (SDK 34)".into(),
            device_model: "Pixel 8".into(),
            manufacturer: "Google".into(),
            app_version: "0.1.0 (1)".into(),
            cpu_abi: "arm64-v8a".into(),
            backend: Backend::Cpu as i32,
            ram_free_bytes: 1 << 30,
            ..Capabilities::default()
        }),
    })))
    .await
    .unwrap();
    let response = client
        .connect(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap();
    let mut inbound = response.into_inner();

    let ack = inbound.message().await.unwrap().unwrap();
    let Some(router_message::Body::HelloAck(ack)) = ack.body else {
        panic!("expected hello ack");
    };
    assert_eq!(ack.router_name, "Test-PC");
    assert_eq!(ack.heartbeat_secs, 10);
    assert!(
        !ack.issued_device_token.is_empty(),
        "first contact must receive a device token"
    );
    let registered = registry.lock().unwrap().get("phone-1").cloned().unwrap();
    assert_eq!(registered.token, ack.issued_device_token);
    assert_eq!(registered.platform.as_deref(), Some("android"));
    assert_eq!(registered.model.as_deref(), Some("Pixel 8"));
    assert_eq!(
        registered.os_version.as_deref(),
        Some("Android 14 (SDK 34)")
    );
    assert_eq!(registered.app_version.as_deref(), Some("0.1.0 (1)"));

    // Status is stored and fed to the scheduler.
    tx.send(WorkerMessage::session(worker_message::Body::Status(
        DeviceStatus {
            device_id: "phone-1".into(),
            active_model: "qwen".into(),
            installed_models: vec!["qwen".into()],
            battery_percent: 80,
            temp_c: 33.0,
            queue_depth: 1,
            backend: 1,
            ..DeviceStatus::default()
        },
    )))
    .await
    .unwrap();

    wait_for(|| async { scheduler.lock().await.worker("phone-1").is_some() }).await;
    assert!(
        scheduler
            .lock()
            .await
            .worker("phone-1")
            .unwrap()
            .can_serve("qwen"),
        "scheduler should know the installed model"
    );
    assert_eq!(
        connections.status("phone-1").await.unwrap().battery_percent,
        80
    );

    // Heartbeats keep the session alive.
    tx.send(WorkerMessage::session(worker_message::Body::Heartbeat(
        bicycle_protocol::v1::Heartbeat {
            device_id: "phone-1".into(),
            sent_unix_ms: 1,
        },
    )))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(connections.is_online("phone-1").await);

    // Closing the worker stream unregisters it.
    drop(tx);
    wait_for(|| async { !connections.is_online("phone-1").await }).await;
    assert!(scheduler.lock().await.worker("phone-1").is_none());

    std::fs::remove_dir_all(dir).unwrap();
}
