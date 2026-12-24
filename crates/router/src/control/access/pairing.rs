//! Router identity, pairing secret and `Hello` verification.
//!
//! The QR code carries a short-lived, single-use *pairing secret*. On first
//! contact the phone presents it in `Hello` and receives a long-lived
//! per-device token in `HelloAck`; later connections use that token. Device
//! tokens live in the [`crate::control::nodes::registry`], the pairing secret lives here.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use bicycle_protocol::{pairing::PairingPayload, version::PROTOCOL_VERSION};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};

pub const PAIRING_FILE: &str = "pairing.json";
/// Entropy of secrets and tokens, in bytes (hex-encoded on disk).
pub const TOKEN_BYTES: usize = 32;
/// How long a QR code stays valid.
pub const PAIRING_TTL: Duration = Duration::from_secs(600);

/// Persistent router identity written to `pairing.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterIdentity {
    pub schema_version: u32,
    /// Random 128-bit id, hex.
    pub router_id: String,
    pub router_name: String,
    /// Long-lived local bearer token for the desktop UI / admin endpoints.
    /// Never embedded in the QR code.
    #[serde(default)]
    pub token: String,
    /// Single-use secret embedded in the QR code.
    #[serde(default)]
    pub pairing_secret: String,
    /// Unix seconds after which `pairing_secret` is rejected (0 = expired).
    #[serde(default)]
    pub pairing_expires_unix: u64,
    /// TLS certificate fingerprint, set once TLS is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_fingerprint: Option<String>,
    pub created_at_unix: u64,
}

impl RouterIdentity {
    fn new(router_name: &str) -> Self {
        Self {
            schema_version: 2,
            router_id: random_hex(16),
            router_name: router_name.to_owned(),
            token: random_hex(TOKEN_BYTES),
            pairing_secret: random_hex(TOKEN_BYTES),
            pairing_expires_unix: now_unix() + PAIRING_TTL.as_secs(),
            cert_fingerprint: None,
            created_at_unix: now_unix(),
        }
    }

    fn rotate_secret(&mut self) {
        self.pairing_secret = random_hex(TOKEN_BYTES);
        self.pairing_expires_unix = now_unix() + PAIRING_TTL.as_secs();
    }
}

/// Owns the router identity and answers trust questions about incoming
/// `Hello` handshakes. Shared across tasks; internally synchronized.
#[derive(Debug)]
pub struct PairingManager {
    path: PathBuf,
    identity: Mutex<RouterIdentity>,
    /// Pending console approvals (runtime only, empty unless enabled).
    approvals: PairingApprovals,
}

impl PairingManager {
    /// Load `pairing.json` or create it with a fresh identity.
    pub fn load_or_create(data_dir: &Path, router_name: &str) -> Result<Self, PairingError> {
        let path = data_dir.join(PAIRING_FILE);
        let identity = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let mut identity: RouterIdentity = serde_json::from_str(&text)?;
                // Migrate identity files written before pairing secrets existed.
                if identity.token.is_empty() {
                    identity.token = random_hex(TOKEN_BYTES);
                }
                if identity.pairing_secret.is_empty() {
                    identity.rotate_secret();
                }
                identity.schema_version = 2;
                identity
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                RouterIdentity::new(router_name)
            }
            Err(err) => return Err(err.into()),
        };
        let manager = Self {
            path,
            identity: Mutex::new(identity),
            approvals: PairingApprovals::new(),
        };
        manager.save()?;
        Ok(manager)
    }

    /// Pending pairing approvals shared with the control API.
    pub fn approvals(&self) -> &PairingApprovals {
        &self.approvals
    }

    /// Snapshot of the identity (lock released when the guard drops).
    pub fn identity(&self) -> std::sync::MutexGuard<'_, RouterIdentity> {
        self.identity.lock().expect("pairing identity poisoned")
    }

    /// Current pairing secret and its expiry (unix seconds).
    pub fn pairing_secret(&self) -> (String, u64) {
        let identity = self.identity();
        (
            identity.pairing_secret.clone(),
            identity.pairing_expires_unix,
        )
    }

    /// Check a secret from `Hello`; it must match and not be expired.
    pub fn verify_pairing_secret(&self, secret: &str) -> Result<(), PairingError> {
        let identity = self.identity();
        check_pairing_secret(&identity, secret)
    }

    /// Check a secret and rotate it in the same lock (single use).
    ///
    /// Two Hellos carrying the same QR secret cannot both succeed: only one
    /// sees the old value.
    pub fn verify_and_consume_pairing_secret(&self, secret: &str) -> Result<(), PairingError> {
        {
            let mut identity = self.identity();
            check_pairing_secret(&identity, secret)?;
            identity.rotate_secret();
        }
        self.save()
    }

    /// Invalidate the current secret and issue a new one (single use).
    pub fn consume_pairing_secret(&self) -> Result<(), PairingError> {
        self.identity().rotate_secret();
        self.save()
    }

    /// Build the QR payload for a reachable address.
    pub fn qr_payload(&self, host: impl Into<String>, port: u16) -> PairingPayload {
        let identity = self.identity();
        PairingPayload {
            v: PROTOCOL_VERSION,
            router_id: identity.router_id.clone(),
            router_name: identity.router_name.clone(),
            host: host.into(),
            port,
            token: identity.pairing_secret.clone(),
            fingerprint: identity.cert_fingerprint.clone(),
        }
    }

    /// Record the TLS certificate fingerprint served by this router.
    pub fn set_cert_fingerprint(&self, fingerprint: Option<String>) -> Result<(), PairingError> {
        self.identity().cert_fingerprint = fingerprint;
        self.save()
    }

    /// Persist the identity (atomic replace, owner-only permissions).
    pub fn save(&self) -> Result<(), PairingError> {
        let json = serde_json::to_string_pretty(&*self.identity())?;
        crate::private_file::write_private(&self.path, json.as_bytes())?;
        Ok(())
    }
}

/// One phone waiting for the user to approve its pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairingRequest {
    pub id: String,
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub model: String,
    pub app_version: String,
    pub peer: String,
    pub requested_at_unix: u64,
}

/// Most pending pairing requests kept; older ones are rejected beyond this.
pub const MAX_PENDING_PAIRINGS: usize = 8;

/// Pending pairing approvals shared by the worker link and the control API.
///
/// Used when `[pairing] require_approval` is on: a phone's first `Hello`
/// waits until the desktop console approves or rejects it.
#[derive(Debug, Clone)]
pub struct PairingApprovals {
    inner: Arc<Mutex<HashMap<String, PendingPairing>>>,
    events: broadcast::Sender<()>,
}

#[derive(Debug)]
struct PendingPairing {
    view: PairingRequest,
    decision: oneshot::Sender<bool>,
}

impl Default for PairingApprovals {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingApprovals {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(16);
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            events,
        }
    }

    /// Register a request and return the channel resolving with the user's
    /// decision. A newer request for the same device replaces the old one
    /// (which is rejected).
    pub fn request(&self, view: PairingRequest) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        {
            let mut inner = self.inner.lock().expect("pairing approvals poisoned");
            let stale: Vec<String> = inner
                .iter()
                .filter(|(_, pending)| pending.view.device_id == view.device_id)
                .map(|(id, _)| id.clone())
                .collect();
            for id in stale {
                if let Some(old) = inner.remove(&id) {
                    let _ = old.decision.send(false);
                }
            }
            while inner.len() >= MAX_PENDING_PAIRINGS {
                let oldest = inner
                    .iter()
                    .min_by_key(|(_, pending)| pending.view.requested_at_unix)
                    .map(|(id, _)| id.clone());
                match oldest {
                    Some(id) => {
                        if let Some(old) = inner.remove(&id) {
                            let _ = old.decision.send(false);
                        }
                    }
                    None => break,
                }
            }
            inner.insert(view.id.clone(), PendingPairing { view, decision: tx });
        }
        let _ = self.events.send(());
        rx
    }

    /// Pending requests, oldest first.
    pub fn list(&self) -> Vec<PairingRequest> {
        let inner = self.inner.lock().expect("pairing approvals poisoned");
        let mut list: Vec<PairingRequest> = inner.values().map(|p| p.view.clone()).collect();
        list.sort_by_key(|view| view.requested_at_unix);
        list
    }

    /// Approve or reject one request; `false` when it is no longer pending.
    pub fn decide(&self, id: &str, approve: bool) -> bool {
        let pending = self
            .inner
            .lock()
            .expect("pairing approvals poisoned")
            .remove(id);
        match pending {
            Some(pending) => {
                let _ = pending.decision.send(approve);
                let _ = self.events.send(());
                true
            }
            None => false,
        }
    }

    /// Forget a request (the phone went away or the wait timed out).
    pub fn withdraw(&self, id: &str) {
        if self
            .inner
            .lock()
            .expect("pairing approvals poisoned")
            .remove(id)
            .is_some()
        {
            let _ = self.events.send(());
        }
    }

    /// Fires whenever the pending set changes (for live UI updates).
    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.events.subscribe()
    }
}

/// Shared check for a pairing secret: present, unexpired and equal.
fn check_pairing_secret(identity: &RouterIdentity, secret: &str) -> Result<(), PairingError> {
    if identity.pairing_expires_unix == 0 || now_unix() >= identity.pairing_expires_unix {
        return Err(PairingError::PairingExpired);
    }
    if !constant_time_eq(secret, &identity.pairing_secret) {
        return Err(PairingError::Unauthorized);
    }
    Ok(())
}

/// Compare two secrets without early exit on the first differing byte.
///
/// Length differences still leak the length, which is acceptable here:
/// tokens have a fixed public length anyway.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Random hex string of `bytes` bytes.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn now_unix() -> u64 {
    bicycle_protocol::time::now_unix()
}

#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid pairing json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("protocol version mismatch: phone={got}, router={expected}")]
    VersionMismatch { got: u32, expected: u32 },
    #[error("unauthorized: invalid pairing secret or device token")]
    Unauthorized,
    #[error("the pairing secret expired; show a new QR code")]
    PairingExpired,
    #[error("certificate fingerprint mismatch")]
    FingerprintMismatch,
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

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
}
