//! Unit tests extracted from `src/` module `control::access::pairing`.
//! Source module: `control::access::pairing`

use bicycle_protocol::time::now_unix;
use bicycle_router::control::access::pairing::*;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-pairing-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn creates_and_reloads_identity() {
    let dir = temp_dir("identity");
    let manager = PairingManager::load_or_create(&dir, "Dev-PC").unwrap();
    let id = manager.identity().router_id.clone();
    assert_eq!(manager.identity().pairing_secret.len(), TOKEN_BYTES * 2);
    assert!(manager.identity().pairing_expires_unix > now_unix());
    assert_eq!(manager.identity().router_name, "Dev-PC");

    let reloaded = PairingManager::load_or_create(&dir, "Ignored").unwrap();
    assert_eq!(reloaded.identity().router_id, id);
    assert_eq!(reloaded.identity().router_name, "Dev-PC");

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn qr_payload_carries_pairing_secret() {
    let dir = temp_dir("qr");
    let manager = PairingManager::load_or_create(&dir, "Dev-PC").unwrap();
    let payload = manager.qr_payload("192.168.1.10", 8443);
    payload.validate().unwrap();
    assert_eq!(payload.router_id, manager.identity().router_id);
    assert_eq!(payload.token, manager.pairing_secret().0);
    assert_eq!(payload.endpoint(), "192.168.1.10:8443");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pairing_secret_is_single_use() {
    let dir = temp_dir("single-use");
    let manager = PairingManager::load_or_create(&dir, "Dev-PC").unwrap();
    let secret = manager.pairing_secret().0;

    manager.verify_pairing_secret(&secret).unwrap();
    assert!(matches!(
        manager.verify_pairing_secret("wrong"),
        Err(PairingError::Unauthorized)
    ));

    manager.consume_pairing_secret().unwrap();
    assert_ne!(manager.pairing_secret().0, secret);
    assert!(matches!(
        manager.verify_pairing_secret(&secret),
        Err(PairingError::Unauthorized)
    ));
    manager
        .verify_pairing_secret(&manager.pairing_secret().0)
        .unwrap();

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn consuming_a_secret_is_atomic_and_single_use() {
    let dir = temp_dir("consume");
    let manager = PairingManager::load_or_create(&dir, "Dev-PC").unwrap();
    let secret = manager.pairing_secret().0;

    manager.verify_and_consume_pairing_secret(&secret).unwrap();
    // The same secret can no longer be verified or consumed: a second
    // Hello racing on one QR cannot get a token.
    assert!(matches!(
        manager.verify_and_consume_pairing_secret(&secret),
        Err(PairingError::Unauthorized)
    ));
    assert!(manager.verify_pairing_secret(&secret).is_err());
    // The rotated secret works.
    manager
        .verify_and_consume_pairing_secret(&manager.pairing_secret().0)
        .unwrap();

    std::fs::remove_dir_all(dir).unwrap();
}

fn pairing_request(id: &str, device: &str) -> PairingRequest {
    PairingRequest {
        id: id.into(),
        device_id: device.into(),
        name: "Pixel".into(),
        platform: "android".into(),
        model: "Pixel 8".into(),
        app_version: "0.1.0".into(),
        peer: "192.168.1.20:5000".into(),
        requested_at_unix: 1,
    }
}

#[tokio::test]
async fn pairing_requests_are_decided_once() {
    let approvals = PairingApprovals::new();
    let decision = approvals.request(pairing_request("r1", "d1"));
    assert_eq!(approvals.list().len(), 1);
    assert!(approvals.decide("r1", true));
    assert!(decision.await.unwrap());
    assert!(approvals.list().is_empty());
    assert!(!approvals.decide("r1", false), "already decided");
}

#[tokio::test]
async fn a_newer_request_replaces_the_same_device() {
    let approvals = PairingApprovals::new();
    let first = approvals.request(pairing_request("r1", "d1"));
    let _second = approvals.request(pairing_request("r2", "d1"));
    assert_eq!(approvals.list().len(), 1);
    assert_eq!(approvals.list()[0].id, "r2");
    assert!(!first.await.unwrap(), "the replaced request is rejected");
}

#[tokio::test]
async fn withdrawing_removes_the_request() {
    let approvals = PairingApprovals::new();
    let _decision = approvals.request(pairing_request("r1", "d1"));
    approvals.withdraw("r1");
    assert!(approvals.list().is_empty());
    assert!(!approvals.decide("r1", true));
}

#[test]
fn expired_secret_is_rejected() {
    let dir = temp_dir("expired");
    let manager = PairingManager::load_or_create(&dir, "Dev-PC").unwrap();
    let secret = {
        let mut identity = manager.identity();
        identity.pairing_expires_unix = now_unix().saturating_sub(1);
        identity.pairing_secret.clone()
    };
    assert!(matches!(
        manager.verify_pairing_secret(&secret),
        Err(PairingError::PairingExpired)
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn migrates_legacy_identity_file() {
    let dir = temp_dir("legacy");
    let legacy = serde_json::json!({
        "schema_version": 1,
        "router_id": "77de00112233445566778899aabbccdd",
        "router_name": "Old-PC",
        "token": "a".repeat(64),
        "created_at_unix": 1
    });
    std::fs::write(dir.join(PAIRING_FILE), legacy.to_string()).unwrap();
    let manager = PairingManager::load_or_create(&dir, "Ignored").unwrap();
    assert_eq!(manager.identity().router_name, "Old-PC");
    assert_eq!(manager.identity().pairing_secret.len(), TOKEN_BYTES * 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn constant_time_eq_matches_equality() {
    assert!(constant_time_eq("abc", "abc"));
    assert!(!constant_time_eq("abc", "abd"));
    assert!(!constant_time_eq("abc", "ab"));
    assert!(constant_time_eq("", ""));
}
