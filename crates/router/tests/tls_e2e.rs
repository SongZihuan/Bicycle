//! TLS loopback test: the worker pins the router certificate fingerprint.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bicycle_protocol::tls::TlsIdentity;
use bicycle_router::{
    control::access::pairing::PairingManager, control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler, control::nodes::worker_link::WorkerLink,
};
use bicycle_worker_core::{
    engine::MockEngine,
    session::{Session, SessionConfig},
};
use tokio::sync::Mutex;
use tokio_stream::wrappers::TcpListenerStream;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("bicycle-tls-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn worker_connects_only_with_pinned_certificate() {
    let dir = temp_dir("pin");
    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let link = WorkerLink::new(
        pairing,
        registry,
        Arc::new(Mutex::new(Scheduler::default())),
    );
    let connections = link.connections.clone();

    let identity = TlsIdentity::generate().unwrap();
    let server_tls = tonic::transport::ServerTlsConfig::new().identity(
        tonic::transport::Identity::from_pem(&identity.cert_pem, &identity.key_pem),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .tls_config(server_tls)
            .unwrap()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    // Matching fingerprint: the session comes online.
    let mut config = SessionConfig::new(format!("https://{addr}"), "phone-1", "", "Pixel");
    config.pairing_secret = pairing_secret;
    config.tls_fingerprint = Some(identity.fingerprint.clone());
    let worker = tokio::spawn(Session::new(config, Box::new(MockEngine::default())).run());
    for _ in 0..300 {
        if connections.is_online("phone-1").await {
            break;
        }
        if worker.is_finished() {
            panic!("worker session ended early: {:?}", worker.await);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        connections.is_online("phone-1").await,
        "worker never came online"
    );

    // Wrong fingerprint: the TLS handshake is rejected.
    let mut bad = SessionConfig::new(format!("https://{addr}"), "phone-2", "", "Pixel");
    bad.pairing_secret = "irrelevant".into();
    bad.tls_fingerprint = Some(format!("sha256:{}", "0".repeat(64)));
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        Session::new(bad, Box::new(MockEngine::default())).run(),
    )
    .await
    .expect("pinned mismatch should fail fast");
    assert!(result.is_err(), "wrong fingerprint must not connect");

    worker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
