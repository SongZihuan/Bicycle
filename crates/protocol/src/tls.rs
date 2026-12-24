//! TLS for the worker link: a self-signed router identity and fingerprint
//! pinning on the worker side.
//!
//! The crypto provider is selected explicitly (`ring`) so every rustls config
//! in the process agrees on one implementation. Call
//! [`install_crypto_provider`] once at startup; the config builders here also
//! pass the provider explicitly, so they never depend on process state.

use std::{fs, path::Path, sync::Arc};

use rustls::{
    ClientConfig, ServerConfig,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::ring,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject},
};
use sha2::{Digest, Sha256};

/// Certificate file name inside the router data directory.
pub const CERT_FILE: &str = "tls-cert.pem";
/// Private key file name inside the router data directory.
pub const KEY_FILE: &str = "tls-key.pem";
/// ALPN protocol for gRPC over HTTP/2.
pub const ALPN_H2: &[u8] = b"h2";

/// Write a file only the owner may read (private keys).
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::{io::Write as _, os::unix::fs::OpenOptionsExt};

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents)
    }
    #[cfg(not(unix))]
    {
        fs::write(path, contents)
    }
}

/// The `ring` crypto provider used across the workspace.
///
/// rustls deprecated it in favour of `aws-lc-rs` (post-quantum support), but
/// the workspace standardises on `ring` (tonic `tls-ring`, Android builds),
/// so the deprecation is acknowledged here once instead of at every use.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    ring::default_provider()
}

// pub fn install_crypto_provider() {
//     if rustls::crypto::aws_lc_rs::default_provider()
//         .install_default()
//         .is_err()
//     {
//         // A provider was already installed for this process; nothing to do.
//     }
// }

/// Install `ring` as the process-wide rustls provider.
///
/// Idempotent: when another provider was already installed the process keeps
/// it, and the config builders in this module still pass `ring` explicitly.
pub fn install_crypto_provider() {
    let _ = ring_provider().install_default();
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(ring_provider())
}

/// Certificate fingerprint: `sha256:<64 lowercase hex>`.
pub fn fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    format!("sha256:{}", hex::encode(digest))
}

/// Router certificate and key, generated on first run and then reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsIdentity {
    pub cert_pem: String,
    pub key_pem: String,
    /// SHA-256 fingerprint of the certificate, pinned by workers.
    pub fingerprint: String,
}

impl TlsIdentity {
    /// Generate a fresh self-signed certificate.
    pub fn generate() -> Result<Self, TlsError> {
        install_crypto_provider();
        let certified = rcgen::generate_simple_self_signed(vec!["bicycle-router".to_owned()])?;
        let cert_pem = certified.cert.pem();
        let key_pem = certified.signing_key.serialize_pem();
        let fingerprint = fingerprint(certified.cert.der());
        Ok(Self {
            cert_pem,
            key_pem,
            fingerprint,
        })
    }

    /// Load `tls-cert.pem` / `tls-key.pem` from `dir`, generating them if missing.
    pub fn load_or_create(dir: &Path) -> Result<Self, TlsError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        match (
            fs::read_to_string(&cert_path),
            fs::read_to_string(&key_path),
        ) {
            (Ok(cert_pem), Ok(key_pem)) => {
                let certs = certs_from_pem(&cert_pem)?;
                let der = certs.first().ok_or(TlsError::MissingCertificate)?;
                Ok(Self {
                    cert_pem,
                    key_pem,
                    fingerprint: fingerprint(der),
                })
            }
            _ => {
                let identity = Self::generate()?;
                fs::create_dir_all(dir)?;
                fs::write(&cert_path, &identity.cert_pem)?;
                // The private key must not be world-readable.
                write_private(&key_path, identity.key_pem.as_bytes())?;
                Ok(identity)
            }
        }
    }

    /// rustls server configuration with HTTP/2 ALPN.
    pub fn server_config(&self) -> Result<ServerConfig, TlsError> {
        let certs = certs_from_pem(&self.cert_pem)?;
        let key = PrivatePkcs8KeyDer::from_pem_slice(self.key_pem.as_bytes())?;
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(certs, key.into())?;
        config.alpn_protocols = vec![ALPN_H2.to_vec()];
        Ok(config)
    }

    /// rustls server configuration for the HTTP API (HTTP/1.1 ALPN).
    ///
    /// Same self-signed identity as the worker link, so a client only pins
    /// one certificate per router.
    pub fn http_server_config(&self) -> Result<ServerConfig, TlsError> {
        let mut config = self.server_config()?;
        config.alpn_protocols = vec![ALPN_HTTP11.to_vec()];
        Ok(config)
    }
}

/// ALPN protocol for HTTP/1.1 over TLS.
pub const ALPN_HTTP11: &[u8] = b"http/1.1";

/// Client configuration that accepts exactly the certificate whose
/// fingerprint matches `pinned`.
pub fn pinned_client_config(pinned: &str) -> Result<ClientConfig, TlsError> {
    let verifier = FingerprintVerifier::new(pinned)?;
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![ALPN_H2.to_vec()];
    Ok(config)
}

pub fn certs_from_pem(pem: &str) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    Ok(CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<Result<Vec<_>, _>>()?)
}

/// Certificate verifier that pins the peer by SHA-256 fingerprint instead of
/// a CA chain.
#[derive(Debug)]
pub struct FingerprintVerifier {
    expected: String,
}

impl FingerprintVerifier {
    pub fn new(expected: &str) -> Result<Self, TlsError> {
        if !crate::pairing::is_valid_fingerprint(expected) {
            return Err(TlsError::InvalidFingerprint(expected.to_owned()));
        }
        Ok(Self {
            expected: expected.to_ascii_lowercase(),
        })
    }
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint(end_entity) == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "certificate fingerprint mismatch".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &ring_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &ring_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        ring_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate generation: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("invalid PEM: {0}")]
    Pem(#[from] rustls::pki_types::pem::Error),
    #[error("no certificate found")]
    MissingCertificate,
    #[error("invalid certificate fingerprint {0:?}")]
    InvalidFingerprint(String),
}

#[cfg(test)]
mod tests {
    use super::certs_from_pem;
    use super::*;
    use crate::pairing::is_valid_fingerprint;
    use rustls::{
        client::danger::ServerCertVerifier,
        pki_types::{ServerName, UnixTime},
    };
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
}
