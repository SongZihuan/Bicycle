//! Pairing payload exchanged via QR code between router and phone.
//!
//! The phone scans the QR, stores `token` plus `fingerprint`, and from then
//! on trusts only a router whose TLS certificate matches the fingerprint and
//! which accepts the token.

use serde::{Deserialize, Serialize};

use crate::{manifest::is_valid_sha256, version::PROTOCOL_VERSION};

/// Minimum accepted token length in characters.
pub const MIN_TOKEN_LEN: usize = 32;

/// Prefix of the clipboard-friendly pairing URL.
pub const PAIR_URL_PREFIX: &str = "bicycle://pair";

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

    /// Encode as `bicycle://pair?payload=<percent-encoded JSON>`.
    ///
    /// Used when scanning the QR is inconvenient: the PC console copies this
    /// URL and the user pastes it into the app's pairing field.
    pub fn to_pair_url(&self) -> String {
        format!(
            "{PAIR_URL_PREFIX}?payload={}",
            percent_encode(&self.to_qr_string())
        )
    }

    /// Parse and validate a scanned QR string or a [`Self::to_pair_url`] link.
    pub fn from_qr_string(value: &str) -> Result<Self, PairingError> {
        let text = decode_pair_url(value.trim())?;
        let payload: Self = serde_json::from_str(&text).map_err(PairingError::Json)?;
        payload.validate()?;
        Ok(payload)
    }
}

/// JSON text carried by a QR payload or a pairing URL (unchanged for JSON).
fn decode_pair_url(value: &str) -> Result<String, PairingError> {
    let Some(rest) = value.strip_prefix(PAIR_URL_PREFIX) else {
        return Ok(value.to_owned());
    };
    let query = rest.strip_prefix('?').unwrap_or(rest);
    let encoded = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("payload="))
        .ok_or_else(|| PairingError::Url("missing payload parameter".into()))?;
    percent_decode(encoded)
}

/// Percent-encode everything outside the URL unreserved set.
fn percent_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0xf) as usize] as char);
        }
    }
    out
}

/// Decode `%XX` escapes; `+` means space, as in query strings.
fn percent_decode(value: &str) -> Result<String, PairingError> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = value
                    .get(index + 1..index + 3)
                    .ok_or_else(|| PairingError::Url("truncated % escape".into()))?;
                let byte = u8::from_str_radix(hex, 16)
                    .map_err(|_| PairingError::Url(format!("invalid % escape %{hex}")))?;
                out.push(byte);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| PairingError::Url("payload is not UTF-8".into()))
}

/// `sha256:` followed by 64 lowercase hex characters.
pub fn is_valid_fingerprint(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(is_valid_sha256)
}

#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    #[error("invalid pairing payload: {0}")]
    Json(serde_json::Error),
    #[error("invalid pairing link: {0}")]
    Url(String),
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
    fn pair_url_roundtrip() {
        let payload = sample();
        let url = payload.to_pair_url();
        assert!(url.starts_with("bicycle://pair?payload="));
        // The URL carries no raw JSON punctuation.
        assert!(!url.contains('{'));
        assert_eq!(PairingPayload::from_qr_string(&url).unwrap(), payload);
    }

    #[test]
    fn pair_url_rejects_bad_links() {
        assert!(matches!(
            PairingPayload::from_qr_string("bicycle://pair?v=1"),
            Err(PairingError::Url(_))
        ));
        assert!(matches!(
            PairingPayload::from_qr_string("bicycle://pair?payload=%zz"),
            Err(PairingError::Url(_))
        ));
    }

    #[test]
    fn percent_helpers_roundtrip() {
        let text = "{\"name\":\"中文 名称\",\"fp\":\"sha256:ab+c\"}";
        assert_eq!(percent_decode(&percent_encode(text)).unwrap(), text);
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
        assert!(matches!(
            p.validate(),
            Err(PairingError::EmptyField("host"))
        ));
    }

    #[test]
    fn rejects_bad_version_and_fingerprint() {
        let mut p = sample();
        p.v = PROTOCOL_VERSION + 1;
        assert!(matches!(
            p.validate(),
            Err(PairingError::UnsupportedVersion(_))
        ));

        let mut p = sample();
        p.fingerprint = Some("sha256:nothex".into());
        assert!(matches!(
            p.validate(),
            Err(PairingError::InvalidFingerprint(_))
        ));

        let mut p = sample();
        p.fingerprint = Some(FP.to_uppercase());
        assert!(matches!(
            p.validate(),
            Err(PairingError::InvalidFingerprint(_))
        ));
    }

    #[test]
    fn fingerprint_format() {
        assert!(is_valid_fingerprint(FP));
        assert!(!is_valid_fingerprint("sha256:"));
        assert!(!is_valid_fingerprint("md5:0123"));
    }
}
