//! PC model repository: the single source of truth for model files.
//!
//! Layout:
//!
//! ```text
//! <root>/
//!   models/
//!     <id>/
//!       manifest.json
//!       <file>.gguf
//! ```

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

use bicycle_protocol::manifest::{ManifestError, ModelManifest, ModelSource};
use serde::{Deserialize, Serialize};

pub const MODELS_DIR: &str = "models";
pub const MANIFEST_FILE: &str = "manifest.json";
/// User-editable model catalog at the repository root.
pub const CATALOG_FILE: &str = "catalog.json";
/// Catalog shipped inside the binary; written to `<root>/catalog.json` on
/// first run so the repository starts with usable development data.
pub const DEFAULT_CATALOG: &str = include_str!("../../../assets/catalog.json");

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

    pub fn list(&self) -> Vec<ModelManifest> {
        self.read().values().cloned().collect()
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

    /// Write the built-in catalog on first run and merge every entry into the
    /// repository. Returns the number of catalog models.
    ///
    /// The catalog is the development-time source of model metadata: editing
    /// `<root>/catalog.json` (an array of manifests or `{"models": [...]}`)
    /// changes which models the router offers after a restart.
    pub fn load_catalog(&self) -> Result<usize, RepoError> {
        let path = self.root.join(CATALOG_FILE);
        if !path.exists() {
            std::fs::create_dir_all(&self.root)?;
            std::fs::write(&path, DEFAULT_CATALOG)?;
        }
        let json = std::fs::read_to_string(&path)?;
        self.seed_catalog(&json)
    }

    /// Parse a catalog and upsert each model, writing `<id>/manifest.json`
    /// when it is missing so a later directory scan finds it too.
    pub fn seed_catalog(&self, json: &str) -> Result<usize, RepoError> {
        let catalog: CatalogFile = serde_json::from_str(json)?;
        let entries = match catalog {
            CatalogFile::List(models) | CatalogFile::Wrapped { models } => models,
        };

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
            if !manifest_path.exists() {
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
    let mut urls = Vec::new();
    for source in &manifest.sources {
        if source.is_remote_http() && !urls.contains(&source.url) {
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

/// `catalog.json` accepts a bare array of manifests or `{"models": [...]}`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CatalogFile {
    List(Vec<ModelManifest>),
    Wrapped { models: Vec<ModelManifest> },
}

