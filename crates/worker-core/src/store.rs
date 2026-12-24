//! Model store on the phone: metadata, quota and LRU eviction.
//!
//! Actual files live under `<root>/models/<id>/`; this module only tracks
//! their state so it stays platform-independent and testable.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use bicycle_protocol::state::DiskState;
use serde::{Deserialize, Serialize};

pub const STATE_FILE: &str = "state.json";

/// Persistent record of one model on the phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRecord {
    pub id: String,
    pub size_bytes: u64,
    pub state: DiskState,
    /// Unix seconds, bumped on sync completion and on load.
    pub last_used: u64,
    #[serde(default)]
    pub sha256_verified: bool,
    /// Bytes already on disk for an unfinished transfer (`.part` files).
    ///
    /// Counted against the quota so failed syncs cannot silently fill the
    /// disk; recomputed from the filesystem when a sync starts or fails.
    #[serde(default)]
    pub partial_bytes: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreState {
    models: BTreeMap<String, ModelRecord>,
    #[serde(default)]
    active_model: Option<String>,
}

/// Model store with a disk quota and LRU eviction.
///
/// Invariants:
/// - the active model is never evicted;
/// - complete models count by size, unfinished ones by their `.part` bytes;
/// - state is persisted to `<root>/state.json`.
#[derive(Debug)]
pub struct ModelStore {
    root: PathBuf,
    quota_bytes: u64,
    state: StoreState,
}

impl ModelStore {
    /// Open the store under `root`, loading `state.json` if present.
    ///
    /// Records still marked `syncing` belong to a process that is gone (this
    /// store runs one sync at a time): they are reconciled to `failed` and
    /// their `.part` bytes recomputed so quota and deletion behave correctly.
    pub fn open(root: PathBuf, quota_bytes: u64) -> Result<Self, StoreError> {
        let state_path = root.join(STATE_FILE);
        let mut state = match std::fs::read_to_string(&state_path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(state) => state,
                Err(err) => {
                    // A truncated write must not permanently disable sync:
                    // keep the broken file aside and rebuild from disk.
                    let backup = root.join("state.json.corrupt");
                    let _ = std::fs::rename(&state_path, &backup);
                    tracing::warn!(%err, path = %backup.display(), "corrupt model store state backed up");
                    Self::recover_from_disk(&root)
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => StoreState::default(),
            Err(err) => return Err(StoreError::Io(err)),
        };
        for record in state.models.values_mut() {
            if record.state != DiskState::Present {
                record.state = DiskState::Failed;
            } else if !Self::has_gguf_of_size(&root.join(&record.id), record.size_bytes) {
                // Overlapping writers or partial renames can leave a wrong-size
                // `.gguf` on disk; do not advertise a corrupt model as present.
                tracing::warn!(id = %record.id, "model marked present does not match size on disk; marking failed");
                record.state = DiskState::Failed;
                record.sha256_verified = false;
            }
        }
        if state.active_model.as_deref().is_some_and(|active| {
            state
                .models
                .get(active)
                .is_none_or(|m| m.state != DiskState::Present)
        }) {
            state.active_model = None;
        }
        let mut store = Self {
            root,
            quota_bytes,
            state,
        };
        let ids: Vec<String> = store.state.models.keys().cloned().collect();
        for id in ids {
            store.refresh_partial(&id);
        }
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn quota_bytes(&self) -> u64 {
        self.quota_bytes
    }

    pub fn active_model(&self) -> Option<&str> {
        self.state.active_model.as_deref()
    }

    pub fn get(&self, id: &str) -> Option<&ModelRecord> {
        self.state.models.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ModelRecord> {
        self.state.models.values()
    }

    /// Bytes used by complete models and by unfinished `.part` transfers.
    pub fn used_bytes(&self) -> u64 {
        self.state
            .models
            .values()
            .map(|m| match m.state {
                DiskState::Present => m.size_bytes,
                _ => m.partial_bytes,
            })
            .sum()
    }

    /// Reserve space for a sync: evicts LRU models until `size_bytes` fits.
    ///
    /// Returns the ids that were evicted (the caller deletes their files).
    pub fn begin_sync(
        &mut self,
        id: &str,
        size_bytes: u64,
        now: u64,
    ) -> Result<Vec<String>, StoreError> {
        if self
            .state
            .models
            .get(id)
            .is_some_and(|m| m.state == DiskState::Present)
        {
            return Ok(Vec::new());
        }
        // A leftover `.part` is resumed, not downloaded again: only the
        // missing bytes need to fit.
        let partial = self.refresh_partial(id);
        let evicted = self.evict_until_fits(size_bytes.saturating_sub(partial), id)?;
        self.state.models.insert(
            id.to_owned(),
            ModelRecord {
                id: id.to_owned(),
                size_bytes,
                state: DiskState::Syncing,
                last_used: now,
                sha256_verified: false,
                partial_bytes: partial,
            },
        );
        Ok(evicted)
    }

    /// Mark a sync as complete and verified.
    pub fn finish_sync(&mut self, id: &str, now: u64) -> Result<(), StoreError> {
        let record = self
            .state
            .models
            .get_mut(id)
            .ok_or_else(|| StoreError::UnknownModel(id.to_owned()))?;
        record.state = DiskState::Present;
        record.sha256_verified = true;
        record.last_used = now;
        record.partial_bytes = 0;
        Ok(())
    }

    /// Mark a sync as failed (keeps the record so the UI can show it) and
    /// account the bytes left in `.part` files for a later resume.
    pub fn fail_sync(&mut self, id: &str) {
        let partial = self.refresh_partial(id);
        if let Some(record) = self.state.models.get_mut(id) {
            record.state = DiskState::Failed;
            record.partial_bytes = partial;
        }
    }

    /// Recompute the bytes held by `.part` files of one model.
    ///
    /// Returns 0 when the directory does not exist (nothing to resume).
    fn refresh_partial(&mut self, id: &str) -> u64 {
        let dir = self.root.join(id);
        let bytes = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
                    .filter_map(|entry| entry.metadata().ok())
                    .filter(|meta| meta.is_file())
                    .map(|meta| meta.len())
                    .sum()
            })
            .unwrap_or(0);
        if let Some(record) = self.state.models.get_mut(id) {
            record.partial_bytes = bytes;
        }
        bytes
    }

    fn has_gguf_of_size(dir: &Path, expected: u64) -> bool {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "gguf"))
            .filter_map(|entry| entry.metadata().ok())
            .any(|meta| meta.len() == expected)
    }

    /// Rebuild `Present` records from model directories carrying a `.verified`
    /// marker (used only when `state.json` is unreadable).
    fn recover_from_disk(root: &Path) -> StoreState {
        let mut state = StoreState::default();
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let id = entry.file_name().to_string_lossy().into_owned();
                let Ok(marker) = std::fs::read_to_string(entry.path().join(".verified")) else {
                    continue;
                };
                if marker.trim().len() != 64 {
                    continue;
                }
                let size_bytes = std::fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|file| file.path().extension().is_some_and(|ext| ext == "gguf"))
                    .filter_map(|file| file.metadata().ok())
                    .map(|meta| meta.len())
                    .max()
                    .unwrap_or(0);
                if size_bytes > 0 {
                    state.models.insert(
                        id.clone(),
                        ModelRecord {
                            id,
                            size_bytes,
                            state: DiskState::Present,
                            last_used: 0,
                            sha256_verified: true,
                            partial_bytes: 0,
                        },
                    );
                }
            }
        }
        state
    }

    /// Set (or clear) the active model. It must be present on disk.
    pub fn set_active(&mut self, id: Option<&str>) -> Result<(), StoreError> {
        if let Some(id) = id {
            let record = self
                .state
                .models
                .get(id)
                .ok_or_else(|| StoreError::UnknownModel(id.to_owned()))?;
            if !record.state.is_installed() {
                return Err(StoreError::NotInstalled(id.to_owned()));
            }
        }
        self.state.active_model = id.map(str::to_owned);
        Ok(())
    }

    /// Bump `last_used` (on load or generation).
    pub fn touch(&mut self, id: &str, now: u64) {
        if let Some(record) = self.state.models.get_mut(id) {
            record.last_used = now;
        }
    }

    /// Remove a model record; clears the active pointer when it matches.
    pub fn remove(&mut self, id: &str) -> Option<ModelRecord> {
        if self.state.active_model.as_deref() == Some(id) {
            self.state.active_model = None;
        }
        self.state.models.remove(id)
    }

    /// Persist `state.json` (write-then-rename).
    pub fn save(&self) -> Result<(), StoreError> {
        let json = serde_json::to_string_pretty(&self.state)?;
        std::fs::create_dir_all(&self.root)?;
        let tmp = self.root.join("state.json.tmp");
        std::fs::write(&tmp, json)?;
        // Windows rename does not replace an existing file; on POSIX the
        // rename is atomic, so a crash can never lose the old state.
        let path = self.root.join(STATE_FILE);
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Evict until `required_bytes` fit, never touching `exclude` (the model
    /// being synced) nor the active model.
    ///
    /// Complete models go first (LRU); only when none is left are failed
    /// partial transfers dropped, since their `.part` files also hold space.
    fn evict_until_fits(
        &mut self,
        required_bytes: u64,
        exclude: &str,
    ) -> Result<Vec<String>, StoreError> {
        let mut evicted = Vec::new();
        while self.used_bytes().saturating_add(required_bytes) > self.quota_bytes {
            let candidate = self
                .state
                .models
                .iter()
                .filter(|(id, m)| {
                    m.state == DiskState::Present
                        && id.as_str() != exclude
                        && Some(id.as_str()) != self.state.active_model.as_deref()
                })
                .min_by_key(|(_, m)| m.last_used)
                .map(|(id, _)| id.clone())
                .or_else(|| {
                    self.state
                        .models
                        .iter()
                        .filter(|(id, m)| m.state == DiskState::Failed && id.as_str() != exclude)
                        .min_by_key(|(_, m)| m.last_used)
                        .map(|(id, _)| id.clone())
                });
            match candidate {
                Some(id) => {
                    self.state.models.remove(&id);
                    evicted.push(id);
                }
                None => {
                    return Err(StoreError::QuotaExceeded {
                        used: self.used_bytes(),
                        required: required_bytes,
                        quota: self.quota_bytes,
                    });
                }
            }
        }
        Ok(evicted)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid state json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unknown model: {0}")]
    UnknownModel(String),
    #[error("model is not installed: {0}")]
    NotInstalled(String),
    #[error("quota exceeded: used {used} + required {required} > quota {quota}")]
    QuotaExceeded {
        used: u64,
        required: u64,
        quota: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bicycle-store-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn preset(store: &mut ModelStore, id: &str, size: u64, last_used: u64) {
        store.begin_sync(id, size, last_used).unwrap();
        store.finish_sync(id, last_used).unwrap();
    }

    #[test]
    fn quota_evicts_least_recently_used() {
        let dir = temp_dir("lru");
        let mut store = ModelStore::open(dir.clone(), 100).unwrap();
        preset(&mut store, "old", 30, 1);
        preset(&mut store, "mid", 30, 2);
        preset(&mut store, "new", 30, 3);
        assert_eq!(store.used_bytes(), 90);

        // 90 used, need 20 more -> evict "old" (30) -> 60 + 20 fits.
        let evicted = store.begin_sync("next", 20, 4).unwrap();
        assert_eq!(evicted, vec!["old".to_owned()]);
        assert!(store.get("old").is_none());
        assert!(store.get("mid").is_some());
        assert!(store.get("new").is_some());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn active_model_is_never_evicted() {
        let dir = temp_dir("active");
        let mut store = ModelStore::open(dir.clone(), 50).unwrap();
        preset(&mut store, "active", 40, 1);
        store.set_active(Some("active")).unwrap();

        let err = store.begin_sync("big", 30, 2).unwrap_err();
        assert!(matches!(err, StoreError::QuotaExceeded { .. }));
        assert!(store.get("active").is_some());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn set_active_requires_installed_model() {
        let dir = temp_dir("setactive");
        let mut store = ModelStore::open(dir.clone(), 100).unwrap();
        assert!(matches!(
            store.set_active(Some("nope")),
            Err(StoreError::UnknownModel(_))
        ));

        store.begin_sync("partial", 10, 1).unwrap();
        assert!(matches!(
            store.set_active(Some("partial")),
            Err(StoreError::NotInstalled(_))
        ));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persistence_roundtrip() {
        let dir = temp_dir("persist");
        {
            let mut store = ModelStore::open(dir.clone(), 100).unwrap();
            std::fs::create_dir_all(dir.join("m1")).unwrap();
            std::fs::write(dir.join("m1/m.gguf"), vec![0u8; 10]).unwrap();
            preset(&mut store, "m1", 10, 5);
            store.set_active(Some("m1")).unwrap();
            store.save().unwrap();
        }
        let store = ModelStore::open(dir.clone(), 100).unwrap();
        assert_eq!(store.active_model(), Some("m1"));
        assert_eq!(store.get("m1").unwrap().size_bytes, 10);
        assert_eq!(store.used_bytes(), 10);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn partial_transfers_count_against_the_quota() {
        let dir = temp_dir("partial");
        let mut store = ModelStore::open(dir.clone(), 100).unwrap();
        store.begin_sync("half", 80, 1).unwrap();
        std::fs::create_dir_all(dir.join("half")).unwrap();
        std::fs::write(dir.join("half/m.gguf.part"), vec![0u8; 80]).unwrap();
        store.fail_sync("half");
        assert_eq!(store.used_bytes(), 80);

        // A new sync evicts the failed partial when nothing else fits.
        let evicted = store.begin_sync("next", 30, 2).unwrap();
        assert_eq!(evicted, vec!["half".to_owned()]);
        assert_eq!(store.used_bytes(), 0);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resuming_a_partial_only_reserves_the_missing_bytes() {
        let dir = temp_dir("resume");
        let mut store = ModelStore::open(dir.clone(), 100).unwrap();
        store.begin_sync("half", 80, 1).unwrap();
        std::fs::create_dir_all(dir.join("half")).unwrap();
        std::fs::write(dir.join("half/m.gguf.part"), vec![0u8; 80]).unwrap();
        store.fail_sync("half");

        let evicted = store.begin_sync("half", 100, 2).unwrap();
        assert!(evicted.is_empty());
        assert_eq!(store.used_bytes(), 80);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remove_clears_active_pointer() {
        let dir = temp_dir("remove");
        let mut store = ModelStore::open(dir.clone(), 100).unwrap();
        preset(&mut store, "m1", 10, 5);
        store.set_active(Some("m1")).unwrap();
        assert!(store.remove("m1").is_some());
        assert_eq!(store.active_model(), None);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reopen_reconciles_stale_syncing_records_and_partial_bytes() {
        let dir = temp_dir("stale-syncing");
        let mut store = ModelStore::open(dir.clone(), 1_000).unwrap();
        store.begin_sync("m1", 100, 1).unwrap();
        std::fs::create_dir_all(dir.join("m1")).unwrap();
        std::fs::write(dir.join("m1/m.gguf.part"), vec![0u8; 40]).unwrap();
        store.save().unwrap();
        drop(store);

        let reopened = ModelStore::open(dir.clone(), 1_000).unwrap();
        let record = reopened.get("m1").expect("m1 record kept");
        assert_eq!(record.state, DiskState::Failed);
        assert_eq!(record.partial_bytes, 40);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn present_record_with_wrong_size_file_is_reconciled_on_open() {
        let dir = temp_dir("wrong-size-present");
        {
            let mut store = ModelStore::open(dir.clone(), 1_000).unwrap();
            std::fs::create_dir_all(dir.join("m1")).unwrap();
            std::fs::write(dir.join("m1/m.gguf"), vec![0u8; 911]).unwrap();
            store.state.models.insert(
                "m1".into(),
                ModelRecord {
                    id: "m1".into(),
                    size_bytes: 639,
                    state: DiskState::Present,
                    last_used: 1,
                    sha256_verified: true,
                    partial_bytes: 0,
                },
            );
            store.set_active(Some("m1")).unwrap();
            store.save().unwrap();
        }
        let reopened = ModelStore::open(dir.clone(), 1_000).unwrap();
        let record = reopened.get("m1").unwrap();
        assert_eq!(record.state, DiskState::Failed);
        assert!(!record.sha256_verified);
        assert_eq!(reopened.active_model(), None);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corrupt_state_json_recovers_verified_models_from_disk() {
        let dir = temp_dir("corrupt-json");
        let model_dir = dir.join("good");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("model.gguf"), vec![1u8; 24]).unwrap();
        std::fs::write(model_dir.join(".verified"), "a".repeat(64)).unwrap();
        std::fs::write(dir.join("state.json"), b"{not valid json").unwrap();

        let store = ModelStore::open(dir.clone(), 1_000).unwrap();
        let record = store.get("good").expect("recovered from .verified marker");
        assert_eq!(record.state, DiskState::Present);
        assert_eq!(record.size_bytes, 24);
        assert!(dir.join("state.json.corrupt").is_file());

        std::fs::remove_dir_all(dir).unwrap();
    }
}
