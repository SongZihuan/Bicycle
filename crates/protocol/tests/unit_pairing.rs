//! Unit tests extracted from `src/` module `pairing`.
//! Source module: `pairing`

use bicycle_protocol::pairing::*;
use bicycle_protocol::version::PROTOCOL_VERSION;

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
