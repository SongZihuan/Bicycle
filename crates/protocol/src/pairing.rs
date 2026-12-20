//! Pairing payload exchanged via QR code between router and phone.
//!
//! The phone scans the QR, stores `token` plus `fingerprint`, and from then
//! on trusts only a router whose TLS certificate matches the fingerprint and
//! which accepts the token.

use serde::{Deserialize, Serialize};

use crate::{manifest::is_valid_sha256, version::PROTOCOL_VERSION};

/// Minimum accepted token length in characters.
pub const MIN_TOKEN_LEN: usize = 32;

/// QR payload: where the router is and how to trust it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingPayload {
    /// Protocol version this payload was produced for.
    pub v: u32,
    pub router_id: String,
    pub router_name: String,
    /// Host or IP the phone should connect to.
    pub host: String,
    pub port: u16,
    /// Bearer token issued by the router.
    pub token: String,
    /// TLS certificate fingerprint, `sha256:<64 lowercase hex>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

impl PairingPayload {
    /// Validate all invariants before trusting a scanned payload.
    pub fn validate(&self) -> Result<(), PairingError> {
        if self.v != PROTOCOL_VERSION {
            return Err(PairingError::UnsupportedVersion(self.v));
        }
        if self.router_id.trim().is_empty() {
            return Err(PairingError::EmptyField("router_id"));
        }
        if self.router_name.trim().is_empty() {
            return Err(PairingError::EmptyField("router_name"));
        }
        if self.host.trim().is_empty() {
            return Err(PairingError::EmptyField("host"));
        }
        if self.port == 0 {
            return Err(PairingError::InvalidPort);
        }
        if self.token.len() < MIN_TOKEN_LEN {
            return Err(PairingError::WeakToken { min: MIN_TOKEN_LEN });
        }
        if let Some(fingerprint) = &self.fingerprint
            && !is_valid_fingerprint(fingerprint)
        {
            return Err(PairingError::InvalidFingerprint(fingerprint.clone()));
        }
        Ok(())
    }

    /// `host:port` for display and connection setup.
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Encode for the QR code.
    pub fn to_qr_string(&self) -> String {
        serde_json::to_string(self).expect("pairing payload is always serializable")
    }

    /// Parse and validate a scanned QR string.
    pub fn from_qr_string(value: &str) -> Result<Self, PairingError> {
        let payload: Self = serde_json::from_str(value).map_err(PairingError::Json)?;
        payload.validate()?;
        Ok(payload)
    }
}

/// `sha256:` followed by 64 lowercase hex characters.
pub fn is_valid_fingerprint(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(is_valid_sha256)
}

#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    #[error("invalid pairing payload: {0}")]
    Json(serde_json::Error),
    #[error("unsupported protocol version {0}")]
    UnsupportedVersion(u32),
    #[error("{0} must not be empty")]
    EmptyField(&'static str),
    #[error("port must not be zero")]
    InvalidPort,
    #[error("token must be at least {min} characters")]
    WeakToken { min: usize },
    #[error("invalid certificate fingerprint {0:?}")]
    InvalidFingerprint(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample() -> PairingPayload {
        PairingPayload {
            v: PROTOCOL_VERSION,
            router_id: "77de00112233445566778899aabbccdd".into(),
            router_name: "Dev-PC".into(),
            host: "192.168.1.10".into(),
            port: 8443,
            token: "a".repeat(64),
            fingerprint: Some(FP.into()),
        }
    }

    #[test]
    fn qr_roundtrip() {
        let payload = sample();
        payload.validate().unwrap();
        let qr = payload.to_qr_string();
        assert_eq!(PairingPayload::from_qr_string(&qr).unwrap(), payload);
    }

    #[test]
    fn endpoint_format() {
        assert_eq!(sample().endpoint(), "192.168.1.10:8443");
    }

    #[test]
    fn rejects_weak_token() {
        let mut p = sample();
        p.token = "short".into();
        assert!(matches!(p.validate(), Err(PairingError::WeakToken { .. })));
    }

    #[test]
    fn rejects_zero_port_and_empty_host() {
        let mut p = sample();
        p.port = 0;
        assert!(matches!(p.validate(), Err(PairingError::InvalidPort)));
        let mut p = sample();
        p.host = "  ".into();
        assert!(matches!(p.validate(), Err(PairingError::EmptyField("host"))));
    }

    #[test]
    fn rejects_bad_version_and_fingerprint() {
        let mut p = sample();
        p.v = PROTOCOL_VERSION + 1;
        assert!(matches!(p.validate(), Err(PairingError::UnsupportedVersion(_))));

        let mut p = sample();
        p.fingerprint = Some("sha256:nothex".into());
        assert!(matches!(p.validate(), Err(PairingError::InvalidFingerprint(_))));

        let mut p = sample();
        p.fingerprint = Some(FP.to_uppercase());
        assert!(matches!(p.validate(), Err(PairingError::InvalidFingerprint(_))));
    }

    #[test]
    fn fingerprint_format() {
        assert!(is_valid_fingerprint(FP));
        assert!(!is_valid_fingerprint("sha256:"));
        assert!(!is_valid_fingerprint("md5:0123"));
    }
}
