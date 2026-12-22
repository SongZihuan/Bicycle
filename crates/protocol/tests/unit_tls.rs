//! Unit tests extracted from `src/` module `tls`.
//! Source module: `tls`

use bicycle_protocol::pairing::is_valid_fingerprint;
use bicycle_protocol::tls::certs_from_pem;
use bicycle_protocol::tls::*;
use rustls::{
    client::danger::ServerCertVerifier,
    pki_types::{ServerName, UnixTime},
};
use sha2::Digest;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("bicycle-tls-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn identity_persists_and_fingerprint_is_stable() {
    let dir = temp_dir("identity");
    let first = TlsIdentity::load_or_create(&dir).unwrap();
    assert!(is_valid_fingerprint(&first.fingerprint));
    assert!(first.server_config().is_ok());

    let second = TlsIdentity::load_or_create(&dir).unwrap();
    assert_eq!(first.fingerprint, second.fingerprint);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pinned_verifier_accepts_only_the_matching_certificate() {
    let identity = TlsIdentity::generate().unwrap();
    let cert = certs_from_pem(&identity.cert_pem).unwrap().remove(0);
    let name = ServerName::try_from("bicycle-router").unwrap();
    let now = UnixTime::since_unix_epoch(Duration::from_secs(0));

    let good = FingerprintVerifier::new(&identity.fingerprint).unwrap();
    good.verify_server_cert(&cert, &[], &name, &[], now)
        .unwrap();

    let other = TlsIdentity::generate().unwrap();
    let bad = FingerprintVerifier::new(&other.fingerprint).unwrap();
    assert!(bad.verify_server_cert(&cert, &[], &name, &[], now).is_err());
}

#[test]
fn rejects_malformed_fingerprint() {
    assert!(matches!(
        FingerprintVerifier::new("md5:00"),
        Err(TlsError::InvalidFingerprint(_))
    ));
}
