//! Router identity, pairing secret and `Hello` verification.
//!
//! The QR code carries a short-lived, single-use *pairing secret*. On first
//! contact the phone presents it in `Hello` and receives a long-lived
//! per-device token in `HelloAck`; later connections use that token. Device
//! tokens live in the [`crate::registry`], the pairing secret lives here.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use bicycle_protocol::{pairing::PairingPayload, version::PROTOCOL_VERSION};
use rand::RngCore;
use serde::{Deserialize, Serialize};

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
        };
        manager.save()?;
        Ok(manager)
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
        if identity.pairing_expires_unix == 0 || now_unix() >= identity.pairing_expires_unix {
            return Err(PairingError::PairingExpired);
        }
        if !constant_time_eq(secret, &identity.pairing_secret) {
            return Err(PairingError::Unauthorized);
        }
        Ok(())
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

    /// Persist the identity (write-then-rename).
    pub fn save(&self) -> Result<(), PairingError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&*self.identity())?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        // Windows rename does not replace an existing file.
        if self.path.exists() {
            std::fs::remove_file(&self.path)?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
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
