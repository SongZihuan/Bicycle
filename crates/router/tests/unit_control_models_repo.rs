//! Unit tests extracted from `src/` module `control::models::repo`.
//! Source module: `control::models::repo`

use bicycle_protocol::manifest::SourceKind;
use bicycle_protocol::manifest::{ModelManifest, ModelSource};
use bicycle_router::control::models::repo::*;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-repo-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_manifest(id: &str, file: &str) -> ModelManifest {
    ModelManifest {
        id: id.into(),
        display_name: "Demo".into(),
        family: None,
        params_b: None,
        quant: Some("Q4_K_M".into()),
        file: file.into(),
        size_bytes: 4,
        sha256: SHA.into(),
        n_ctx_max: 4096,
        n_ctx_default: None,
        chat_template: None,
        mmproj: None,
        min_ram_mb: None,
        min_free_disk_mb: None,
        llama_cpp_min_build: None,
        license: None,
        logo: None,
        sources: vec![ModelSource {
            kind: SourceKind::Lan,
            url: "http://pc/m.gguf".into(),
            priority: 0,
        }],
    }
}

fn write_model(root: &Path, id: &str) {
    let dir = root.join(MODELS_DIR).join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = sample_manifest(id, "demo.gguf");
    std::fs::write(
        dir.join(MANIFEST_FILE),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("demo.gguf"), b"gguf").unwrap();
}

#[test]
fn scans_valid_models() {
    let root = temp_dir("scan");
    write_model(&root, "demo");

    let repo = ModelRepository::open(root.clone()).unwrap();
    assert_eq!(repo.len(), 1);
    assert!(repo.get("demo").is_some());
    assert_eq!(repo.list().len(), 1);

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn upsert_remove_and_rescan() {
    let root = temp_dir("mutate");
    write_model(&root, "demo");
    let repo = ModelRepository::open(root.clone()).unwrap();

    let mut other = sample_manifest("other", "other.gguf");
    other.id = "other".into();
    repo.upsert(other);
    assert_eq!(repo.len(), 2);
    assert!(repo.remove("other").is_some());
    assert_eq!(repo.len(), 1);

    // rescan picks up a model added on disk and drops the deleted one.
    write_model(&root, "fresh");
    std::fs::remove_dir_all(root.join(MODELS_DIR).join("demo")).unwrap();
    repo.rescan().unwrap();
    assert!(repo.get("fresh").is_some());
    assert!(repo.get("demo").is_none());

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_root_is_empty() {
    let root = temp_dir("empty");
    let repo = ModelRepository::open(root.clone()).unwrap();
    assert!(repo.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn skips_manifest_with_mismatched_directory() {
    let root = temp_dir("mismatch");
    write_model(&root, "demo");
    std::fs::rename(
        root.join(MODELS_DIR).join("demo"),
        root.join(MODELS_DIR).join("other"),
    )
    .unwrap();

    let repo = ModelRepository::open(root.clone()).unwrap();
    assert!(repo.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resolves_a_local_logo_file() {
    let root = temp_dir("logo");
    write_model(&root, "demo");
    let dir = root.join(MODELS_DIR).join("demo");
    std::fs::write(dir.join("logo.png"), b"png").unwrap();
    let mut manifest = sample_manifest("demo", "demo.gguf");
    manifest.logo = Some("logo.png".into());
    std::fs::write(
        dir.join(MANIFEST_FILE),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();

    let repo = ModelRepository::open(root.clone()).unwrap();
    let path = repo.resolve_logo("demo").unwrap().unwrap();
    assert!(path.ends_with("logo.png"));
    assert!(repo.resolve_logo("missing").unwrap().is_none());

    // A badge or URL logo has no local file.
    manifest.logo = Some("qwen".into());
    std::fs::write(
        dir.join(MANIFEST_FILE),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
    let repo = ModelRepository::open(root.clone()).unwrap();
    assert!(repo.resolve_logo("demo").unwrap().is_none());

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resolves_only_the_manifest_file() {
    let root = temp_dir("resolve");
    write_model(&root, "demo");
    let repo = ModelRepository::open(root.clone()).unwrap();

    let path = repo.resolve_file("demo", "demo.gguf").unwrap();
    assert_eq!(
        path,
        root.join(MODELS_DIR)
            .join("demo")
            .join("demo.gguf")
            .canonicalize()
            .unwrap()
    );

    assert!(matches!(
        repo.resolve_file("demo", "other.gguf"),
        Err(RepoError::FileMismatch { .. })
    ));
    assert!(matches!(
        repo.resolve_file("nope", "demo.gguf"),
        Err(RepoError::ModelNotFound(_))
    ));

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn seeds_the_builtin_catalog() {
    let root = temp_dir("catalog");
    let repo = ModelRepository::open(root.clone()).unwrap();
    let loaded = repo.load_catalog().unwrap();
    let default: serde_json::Value = serde_json::from_str(DEFAULT_CATALOG).unwrap();
    let first_id = default["models"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(loaded, default["models"].as_array().unwrap().len());
    assert!(root.join(CATALOG_FILE).exists());
    assert!(repo.get(&first_id).is_some());

    // Materialized manifests survive a rescan.
    repo.rescan().unwrap();
    assert!(repo.get(&first_id).is_some());

    // A bare array of manifests is accepted too.
    let single = sample_manifest("bare", "demo.gguf");
    let json = serde_json::to_string(&vec![single]).unwrap();
    assert_eq!(repo.seed_catalog(&json).unwrap(), 1);
    assert!(repo.get("bare").is_some());

    // Invalid entries are reported, not silently dropped.
    let bad = json.replace("\"n_ctx_max\":4096", "\"n_ctx_max\":1");
    assert!(matches!(
        repo.seed_catalog(&bad),
        Err(RepoError::InvalidManifest { .. })
    ));

    // The catalog file is repository data: dropping a model from the
    // in-memory view never rewrites it, so it is re-seeded on next start.
    repo.remove(&first_id);
    let on_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(CATALOG_FILE)).unwrap()).unwrap();
    assert!(
        on_disk["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == first_id.as_str())
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_malformed_catalog() {
    let root = temp_dir("catalog-bad");
    let repo = ModelRepository::open(root.clone()).unwrap();
    assert!(matches!(
        repo.seed_catalog("{ not json"),
        Err(RepoError::Json(_))
    ));
    std::fs::remove_dir_all(root).unwrap();
}
