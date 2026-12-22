
use bicycle_protocol::manifest::*;

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn sample() -> ModelManifest {
    ModelManifest {
        id: "qwen2.5-7b-instruct-q4_k_m".into(),
        display_name: "Qwen2.5 7B Instruct (Q4_K_M)".into(),
        family: Some("qwen2.5".into()),
        params_b: Some(7.6),
        quant: Some("Q4_K_M".into()),
        file: "qwen2.5-7b-instruct-q4_k_m.gguf".into(),
        size_bytes: 4_683_072_000,
        sha256: SHA.into(),
        n_ctx_max: 32768,
        n_ctx_default: Some(8192),
        chat_template: Some("chatml".into()),
        mmproj: None,
        min_ram_mb: Some(6144),
        min_free_disk_mb: Some(5500),
        llama_cpp_min_build: Some("b4000".into()),
        license: Some("apache-2.0".into()),
        logo: Some("qwen".into()),
        sources: vec![
            ModelSource {
                kind: SourceKind::Lan,
                url: "http://pc.local:8443/m.gguf".into(),
                priority: 0,
            },
            ModelSource {
                kind: SourceKind::Hf,
                url: "https://huggingface.co/x".into(),
                priority: 1,
            },
        ],
    }
}

#[test]
fn valid_manifest_roundtrips() {
    let m = sample();
    m.validate().unwrap();
    let json = serde_json::to_string(&m).unwrap();
    assert_eq!(ModelManifest::from_json(&json).unwrap(), m);
}

#[test]
fn rejects_bad_id() {
    let mut m = sample();
    m.id = "Qwen 7B".into();
    assert!(matches!(m.validate(), Err(ManifestError::InvalidId(_))));
}

#[test]
fn rejects_non_gguf_file() {
    let mut m = sample();
    m.file = "model.bin".into();
    assert!(matches!(m.validate(), Err(ManifestError::InvalidFile(_))));
}

#[test]
fn rejects_uppercase_sha() {
    let mut m = sample();
    m.sha256 = SHA.to_uppercase();
    assert!(matches!(m.validate(), Err(ManifestError::InvalidSha256(_))));
}

#[test]
fn rejects_default_context_over_max() {
    let mut m = sample();
    m.n_ctx_default = Some(m.n_ctx_max + 1);
    assert!(matches!(
        m.validate(),
        Err(ManifestError::DefaultContextTooLarge)
    ));
}

#[test]
fn logo_accepts_a_badge_or_a_url() {
    let mut m = sample();
    m.logo = Some("qwen".into());
    m.validate().unwrap();
    m.logo = Some("https://example.com/qwen.png".into());
    m.validate().unwrap();
    // Paths and other schemes are rejected: the value is a badge key or
    // an http(s) URL, never a local path.
    for bad in ["../escape", "file:///etc/passwd", "", "a/b"] {
        m.logo = Some(bad.into());
        assert!(
            matches!(m.validate(), Err(ManifestError::InvalidLogo(_))),
            "{bad:?} must be rejected"
        );
    }

    // Only a plain image file name is a local logo; URLs and badges are not.
    m.logo = Some("logo.png".into());
    m.validate().unwrap();
    assert_eq!(m.logo_file(), Some("logo.png"));
    m.logo = Some("qwen".into());
    assert_eq!(m.logo_file(), None);
    m.logo = Some("https://example.com/qwen.svg".into());
    m.validate().unwrap();
    assert_eq!(m.logo_file(), None, "a URL is not a local file");
}

#[test]
fn rejects_no_sources() {
    let mut m = sample();
    m.sources.clear();
    assert!(matches!(m.validate(), Err(ManifestError::NoSources)));
}

#[test]
fn id_rules() {
    assert!(is_valid_id("qwen2.5-7b_q4"));
    assert!(!is_valid_id(""));
    assert!(!is_valid_id("-leading"));
    assert!(!is_valid_id("Upper"));
    assert!(!is_valid_id(&"a".repeat(129)));
}
