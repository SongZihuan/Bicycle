//! PC model repository: the single source of truth for model files.
//!
//! Layout:
//!
//! ```text
//! <root>/
//!   catalog.json           # versioned model catalog (see [`super::catalog`])
//!   models/
//!     <id>/
//!       manifest.json      # includes `model_type`: `"chat"` or `"embedding"`
//!       <file>.gguf
//! ```

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

use bicycle_protocol::manifest::{ManifestError, ModelManifest, ModelSource, ModelType};

use serde::Serialize;

use super::catalog;

pub const MODELS_DIR: &str = "models";
pub const MANIFEST_FILE: &str = "manifest.json";

/// One repository entry as served to phones and apps.
///
/// Flattens the manifest so a client sees the same fields as
/// `catalog.json`/`manifest.json`, plus what it needs to download the file.
#[derive(Debug, Clone, Serialize)]
pub struct RepoEntry {
    #[serde(flatten)]
    pub manifest: ModelManifest,
    /// The complete GGUF is in the PC repository.
    pub downloaded: bool,
    /// Router-relative path of the model file (`/models/{id}/{file}`); a
    /// phone prefixes its router base URL.
    pub download_path: String,
    /// Public path of the model's logo (local image or builtin family mark).
    pub logo_path: String,
    /// Sources a phone can fetch directly from the internet (HTTP(S)).
    pub remote_sources: Vec<ModelSource>,
    /// PC downloader state (`queued`/`downloading`/`...`); filled by the HTTP
    /// handler from the download manager.
    #[serde(default)]
    pub download_state: String,
    /// Last PC download error, when `download_state == "failed"`.
    #[serde(default)]
    pub download_error: String,
    /// Bytes downloaded so far on the PC for an unfinished transfer.
    #[serde(default)]
    pub pc_received_bytes: u64,
}

impl ModelRepository {
    /// Snapshot of every model with the fields phones need.
    pub fn entries(&self) -> Vec<RepoEntry> {
        self.read()
            .values()
            .map(|manifest| RepoEntry {
                download_path: format!("/{MODELS_DIR}/{}/{}", manifest.id, manifest.file),
                logo_path: format!("/model-logos/{}", manifest.id),
                downloaded: self.is_downloaded(manifest),
                remote_sources: manifest
                    .sources
                    .iter()
                    .filter(|source| source.is_remote_http())
                    .cloned()
                    .collect(),
                download_state: String::new(),
                download_error: String::new(),
                pc_received_bytes: 0,
                manifest: manifest.clone(),
            })
            .collect()
    }
}

/// In-memory view of the repository, scanned once at startup.
///
/// The map is behind an `RwLock` so the downloader can add a model when a
/// transfer completes and remove it when it is deleted; the HTTP layer keeps
/// seeing a consistent snapshot.
#[derive(Debug)]
pub struct ModelRepository {
    root: PathBuf,
    models: RwLock<BTreeMap<String, ModelManifest>>,
}

impl ModelRepository {
    /// Scan `<root>/models/*/manifest.json` and load every valid manifest.
    ///
    /// Invalid manifests are skipped with a warning; a missing models
    /// directory is treated as an empty repository.
    pub fn open(root: PathBuf) -> Result<Self, RepoError> {
        let models = scan(&root)?;
        Ok(Self {
            root,
            models: RwLock::new(models),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, ModelManifest>> {
        self.models.read().expect("model repository poisoned")
    }

    pub fn get(&self, id: &str) -> Option<ModelManifest> {
        self.read().get(id).cloned()
    }

    /// Context size to request when loading `id` on a worker: explicit
    /// `requested` > catalog `n_ctx_default` > `fallback`, capped by
    /// `n_ctx_max`. Unknown models use `requested` or `fallback`.
    pub fn load_n_ctx(&self, id: &str, requested: Option<u32>, fallback: u32) -> u32 {
        match self.get(id) {
            Some(manifest) => manifest.resolve_n_ctx(requested, fallback),
            None => requested.filter(|n| *n > 0).unwrap_or(fallback),
        }
    }

    pub fn list(&self) -> Vec<ModelManifest> {
        self.read().values().cloned().collect()
    }

    /// Models of the given [`ModelType`] (chat vs embedding), ordered by id.
    pub fn list_by_type(&self, model_type: ModelType) -> Vec<ModelManifest> {
        self.read()
            .values()
            .filter(|manifest| manifest.model_type == model_type)
            .cloned()
            .collect()
    }

    /// Preferred embedding model when a caller does not name one: delegates
    /// to [`Self::preferred_embedding_model`] with no explicit override.
    pub fn default_embedding_model(&self) -> Option<ModelManifest> {
        self.preferred_embedding_model(None)
    }

    /// Stable embedding model choice:
    /// 1. `configured` id if non-empty/`"auto"` and present in the catalog as an
    ///    embedding model (even if not downloaded yet — downloads can start).
    /// 2. Bundled default `DEFAULT_EMBEDDING_MODEL_ID` if catalogued.
    /// 3. First downloaded embedding model, then first catalogued one.
    ///
    /// Deliberately never inspects what model a worker currently has loaded:
    /// alphabetical-first or worker-active choices caused embedding models to
    /// drift between collections.
    pub fn preferred_embedding_model(&self, configured: Option<&str>) -> Option<ModelManifest> {
        let candidates = self.list_by_type(ModelType::Embedding);
        if let Some(id) = configured
            .map(str::trim)
            .filter(|id| !id.is_empty() && *id != "auto")
            && let Some(manifest) = candidates.iter().find(|m| m.id == id)
        {
            return Some(manifest.clone());
        }
        if let Some(manifest) = candidates
            .iter()
            .find(|m| m.id == bicycle_protocol::manifest::DEFAULT_EMBEDDING_MODEL_ID)
        {
            return Some(manifest.clone());
        }
        candidates
            .iter()
            .find(|manifest| self.is_downloaded(manifest))
            .or_else(|| candidates.first())
            .cloned()
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// Add or replace a model (e.g. when a download completes).
    pub fn upsert(&self, manifest: ModelManifest) -> Option<ModelManifest> {
        self.models
            .write()
            .expect("model repository poisoned")
            .insert(manifest.id.clone(), manifest)
    }

    /// Forget a model (e.g. after its files were deleted).
    pub fn remove(&self, id: &str) -> Option<ModelManifest> {
        self.models
            .write()
            .expect("model repository poisoned")
            .remove(id)
    }

    /// Re-read manifests from disk, dropping entries whose directory is gone.
    pub fn rescan(&self) -> Result<(), RepoError> {
        let models = scan(&self.root)?;
        *self.models.write().expect("model repository poisoned") = models;
        Ok(())
    }

    /// Load `<root>/catalog.json` and merge every entry into the repository.
    ///
    /// Refreshing and `catalog_version` rules live in [`catalog::read_or_refresh`].
    /// Returns the number of catalog models.
    pub fn load_catalog(&self) -> Result<usize, RepoError> {
        let json = catalog::read_or_refresh(&self.root)?;
        self.seed_catalog(&json)
    }

    /// Parse a catalog and upsert each model, writing `<id>/manifest.json`
    /// when it is missing so a later directory scan finds it too.
    pub fn seed_catalog(&self, json: &str) -> Result<usize, RepoError> {
        let entries = catalog::parse(json)?;

        let mut count = 0;
        for manifest in entries {
            manifest
                .validate()
                .map_err(|source| RepoError::InvalidManifest {
                    id: manifest.id.clone(),
                    source,
                })?;
            let dir = self.root.join(MODELS_DIR).join(&manifest.id);
            std::fs::create_dir_all(&dir)?;
            let manifest_path = dir.join(MANIFEST_FILE);
            // Write when missing or stale so `catalog.json` edits also reach
            // disk and survive the next `scan()` / restart.
            let stale = std::fs::read_to_string(&manifest_path)
                .ok()
                .and_then(|json| ModelManifest::from_json(&json).ok())
                .is_none_or(|existing| existing != manifest);
            if stale {
                std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;
            }
            self.upsert(manifest);
            count += 1;
        }
        Ok(count)
    }

    /// Whether the model's GGUF file is present with the expected size.
    pub fn is_downloaded(&self, manifest: &ModelManifest) -> bool {
        let path = self
            .root
            .join(MODELS_DIR)
            .join(&manifest.id)
            .join(&manifest.file);
        std::fs::metadata(&path).is_ok_and(|meta| meta.len() == manifest.size_bytes)
    }

    /// Resolve a requested model file to an absolute path, rejecting any
    /// file name that is not the manifest's own file and any path that
    /// escapes the model directory.
    pub fn resolve_file(&self, id: &str, file: &str) -> Result<PathBuf, RepoError> {
        let manifest = self
            .read()
            .get(id)
            .cloned()
            .ok_or_else(|| RepoError::ModelNotFound(id.to_owned()))?;
        if manifest.file != file {
            return Err(RepoError::FileMismatch {
                id: id.to_owned(),
                file: file.to_owned(),
            });
        }

        let dir = self.root.join(MODELS_DIR).join(id);
        let path = dir.join(file);
        let canon_dir = dir.canonicalize()?;
        let canon_path = path.canonicalize()?;
        if !canon_path.starts_with(&canon_dir) {
            return Err(RepoError::PathEscape);
        }
        Ok(canon_path)
    }

    /// Resolve the model's local logo image, if the manifest names one.
    ///
    /// Only a plain image file name inside the model directory is accepted;
    /// `None` when there is no such logo (URL or builtin badge).
    pub fn resolve_logo(&self, id: &str) -> Result<Option<PathBuf>, RepoError> {
        let Some(manifest) = self.get(id) else {
            return Ok(None);
        };
        let Some(file) = manifest.logo_file() else {
            return Ok(None);
        };
        let dir = self.root.join(MODELS_DIR).join(id);
        let Ok(canon_dir) = dir.canonicalize() else {
            return Ok(None);
        };
        let Ok(canon_path) = dir.join(file).canonicalize() else {
            return Ok(None);
        };
        if !canon_path.starts_with(&canon_dir) || !canon_path.is_file() {
            return Err(RepoError::PathEscape);
        }
        Ok(Some(canon_path))
    }
}

/// External HTTP(S) sources a phone can download from directly.
///
/// The LAN file server is not in here: the worker gets it as `download_url`
/// (with the device token). Mirrors never receive that token.
pub fn mirror_urls(manifest: &ModelManifest) -> Vec<String> {
    let mut sources: Vec<_> = manifest
        .sources
        .iter()
        .filter(|source| source.is_remote_http())
        .collect();
    sources.sort_by_key(|source| source.priority);
    let mut urls: Vec<String> = Vec::new();
    for source in sources {
        if !urls.contains(&source.url) {
            urls.push(source.url.clone());
        }
    }
    urls
}

/// Read every valid `<root>/models/*/manifest.json`.
fn scan(root: &Path) -> Result<BTreeMap<String, ModelManifest>, RepoError> {
    let models_dir = root.join(MODELS_DIR);
    let mut models = BTreeMap::new();
    if !models_dir.is_dir() {
        return Ok(models);
    }
    for entry in std::fs::read_dir(&models_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let manifest_path = entry.path().join(MANIFEST_FILE);
        if !manifest_path.is_file() {
            continue;
        }
        let json = match std::fs::read_to_string(&manifest_path) {
            Ok(json) => json,
            Err(err) => {
                tracing::warn!(path = %manifest_path.display(), %err, "manifest unreadable; skipped");
                continue;
            }
        };
        match ModelManifest::from_json(&json) {
            Ok(manifest) if manifest.id == dir_name => {
                models.insert(manifest.id.clone(), manifest);
            }
            Ok(manifest) => {
                tracing::warn!(
                    dir = %dir_name,
                    id = %manifest.id,
                    "manifest id does not match its directory name; skipped"
                );
            }
            Err(err) => {
                tracing::warn!(path = %manifest_path.display(), %err, "invalid manifest; skipped");
            }
        }
    }
    Ok(models)
}

#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid catalog json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid catalog manifest {id:?}: {source}")]
    InvalidManifest {
        id: String,
        #[source]
        source: ManifestError,
    },
    #[error("model not found: {0}")]
    ModelNotFound(String),
    #[error("file {file:?} does not belong to model {id:?}")]
    FileMismatch { id: String, file: String },
    #[error("resolved path escapes the model directory")]
    PathEscape,
}

#[cfg(test)]
mod tests {
    use super::super::catalog::{CATALOG_FILE, DEFAULT_CATALOG};
    use super::*;
    use bicycle_protocol::manifest::SourceKind;
    use bicycle_protocol::manifest::{ModelManifest, ModelSource};
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn catalog_version(json: &str) -> u64 {
        serde_json::from_str::<serde_json::Value>(json).unwrap()["catalog_version"]
            .as_u64()
            .unwrap_or(0)
    }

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
            model_type: ModelType::Chat,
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
            serde_json::from_str(&std::fs::read_to_string(root.join(CATALOG_FILE)).unwrap())
                .unwrap();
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
    fn load_catalog_keeps_on_disk_edits_when_version_matches() {
        let root = temp_dir("catalog-same-version");
        let repo = ModelRepository::open(root.clone()).unwrap();
        repo.load_catalog().unwrap();

        let path = root.join(CATALOG_FILE);
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        value["models"][0]["display_name"] = serde_json::json!("本地自定义名称");
        std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();

        repo.load_catalog().unwrap();
        let first_id = value["models"][0]["id"].as_str().unwrap();
        assert_eq!(repo.get(first_id).unwrap().display_name, "本地自定义名称");
        assert_eq!(
            value["catalog_version"],
            serde_json::Value::from(catalog_version(DEFAULT_CATALOG))
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn load_catalog_replaces_on_disk_when_version_missing_or_different() {
        let root = temp_dir("catalog-stale-version");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(CATALOG_FILE);

        // Version differs: replaced by the bundled catalog.
        let mut value: serde_json::Value = serde_json::from_str(DEFAULT_CATALOG).unwrap();
        value["catalog_version"] = serde_json::json!(0);
        value["models"] = serde_json::json!([sample_manifest("stale-model", "stale.gguf")]);
        std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();

        let repo = ModelRepository::open(root.clone()).unwrap();
        repo.load_catalog().unwrap();
        assert!(repo.get("stale-model").is_none());
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(catalog_version(&on_disk), catalog_version(DEFAULT_CATALOG));
        let default_count =
            serde_json::from_str::<serde_json::Value>(DEFAULT_CATALOG).unwrap()["models"]
                .as_array()
                .unwrap()
                .len();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&on_disk).unwrap()["models"]
                .as_array()
                .unwrap()
                .len(),
            default_count
        );

        // Legacy bare array (no catalog_version): also replaced.
        let bare =
            serde_json::to_string(&vec![sample_manifest("bare-model", "bare.gguf")]).unwrap();
        std::fs::write(&path, bare).unwrap();
        repo.load_catalog().unwrap();
        assert!(repo.get("bare-model").is_none());
        assert!(repo.get("qwen2.5-1.5b-instruct-q4_k_m").is_some());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn load_n_ctx_uses_catalog_defaults_for_known_models() {
        let root = temp_dir("load-ctx");
        let repo = ModelRepository::open(root.clone()).unwrap();
        let mut manifest = sample_manifest("demo", "demo.gguf");
        manifest.n_ctx_max = 16384;
        manifest.n_ctx_default = Some(4096);
        repo.upsert(manifest);

        assert_eq!(repo.load_n_ctx("demo", None, 8192), 4096);
        assert_eq!(repo.load_n_ctx("demo", Some(2048), 8192), 2048);
        assert_eq!(repo.load_n_ctx("demo", Some(32768), 8192), 16384);
        assert_eq!(repo.load_n_ctx("missing", None, 8192), 8192);
        assert_eq!(repo.load_n_ctx("missing", Some(1024), 8192), 1024);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filters_by_model_type_and_picks_downloaded_embedding_default() {
        let root = temp_dir("model-types");
        let repo = ModelRepository::open(root.clone()).unwrap();
        repo.upsert(sample_manifest("chat-a", "a.gguf"));

        let mut embed_a = sample_manifest("embed-a", "ea.gguf");
        embed_a.model_type = ModelType::Embedding;
        repo.upsert(embed_a.clone());
        let mut embed_b = sample_manifest("embed-b", "eb.gguf");
        embed_b.model_type = ModelType::Embedding;
        repo.upsert(embed_b.clone());

        assert_eq!(repo.list_by_type(ModelType::Chat).len(), 1);
        assert_eq!(repo.list_by_type(ModelType::Embedding).len(), 2);
        assert_eq!(repo.default_embedding_model().unwrap().id, "embed-a");

        // Once `embed-b` is downloaded on disk, it wins over `embed-a`.
        let dir_b = root.join(MODELS_DIR).join("embed-b");
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::write(
            dir_b.join(MANIFEST_FILE),
            serde_json::to_string(&embed_b).unwrap(),
        )
        .unwrap();
        std::fs::write(dir_b.join("eb.gguf"), b"gguf").unwrap();
        assert_eq!(repo.default_embedding_model().unwrap().id, "embed-b");
        assert_eq!(repo.list_by_type(ModelType::Chat)[0].id, "chat-a");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pinned_default_embedding_model_beats_alphabetical_and_downloaded_models() {
        let root = temp_dir("pinned-embedding");
        let repo = ModelRepository::open(root.clone()).unwrap();
        let mut small = sample_manifest("aaa-minilm", "a.gguf");
        small.model_type = ModelType::Embedding;
        repo.upsert(small);
        let pinned_id = bicycle_protocol::manifest::DEFAULT_EMBEDDING_MODEL_ID;
        let mut pinned = sample_manifest(pinned_id, "bge.gguf");
        pinned.model_type = ModelType::Embedding;
        repo.upsert(pinned);

        assert_eq!(repo.default_embedding_model().unwrap().id, pinned_id);
        assert_eq!(
            repo.preferred_embedding_model(Some("")).unwrap().id,
            pinned_id
        );
        assert_eq!(
            repo.preferred_embedding_model(Some("aaa-minilm"))
                .unwrap()
                .id,
            "aaa-minilm"
        );
        // Explicit chat model is not accepted as embedding default.
        assert_eq!(
            repo.preferred_embedding_model(Some("chat-only"))
                .unwrap()
                .id,
            pinned_id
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
}
