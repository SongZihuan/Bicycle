//! Local model deletion from the platform UI (online or offline).

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use bicycle_protocol::v1::ErrorCode;

use super::{runner::RunnerHandle, status::StatusReporter, store::ModelStore};

/// Why a model deletion was refused or failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeleteModelError {
    #[error("invalid model id")]
    InvalidId,
    #[error("unload the model before deleting it")]
    Active,
    #[error("the model is still syncing")]
    Syncing,
    #[error("this worker has no model store; delete is not available")]
    NoStore,
    #[error("delete model files: {0}")]
    Io(String),
}

impl DeleteModelError {
    /// Wire error code for the router-issued `DeleteModelRequest` path.
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidId | Self::NoStore => ErrorCode::Protocol,
            Self::Active => ErrorCode::ModelSwitching,
            Self::Syncing => ErrorCode::SyncFailed,
            Self::Io(_) => ErrorCode::Internal,
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::Syncing | Self::Io(_))
    }
}

/// Local model management for the platform UI, independent of the router
/// link (deleting works while reconnecting or offline).
#[derive(Clone)]
pub struct ModelAdmin {
    pub(crate) store: Option<Arc<Mutex<ModelStore>>>,
    pub(crate) installed: Arc<Mutex<Vec<String>>>,
    pub syncing: Arc<Mutex<Option<String>>>,
    pub(crate) runner: RunnerHandle,
    pub(crate) status: StatusReporter,
}

impl ModelAdmin {
    /// Delete one model's files and store record, refusing while it is loaded
    /// or a sync of it is in flight.
    ///
    /// Does not notify the router; call [`Self::publish_status`] afterwards so
    /// a connected router learns the new installed list.
    pub async fn delete_model(&self, model_id: &str) -> Result<(), DeleteModelError> {
        let store = self.store.as_ref().ok_or(DeleteModelError::NoStore)?;
        if !bicycle_protocol::manifest::is_valid_id(model_id) {
            return Err(DeleteModelError::InvalidId);
        }
        // The store record may still say Present between spawning a sync and
        // its first write: the in-memory marker is the authoritative one.
        if self.runner.status().active_model.as_deref() == Some(model_id) {
            return Err(DeleteModelError::Active);
        }
        // The in-memory `syncing` marker is the authoritative one: a stale
        // `Syncing` record in state.json (or a record between begin_sync and
        // disk write) must not block deleting an interrupted download.
        if self
            .syncing
            .lock()
            .expect("syncing model poisoned")
            .as_deref()
            == Some(model_id)
        {
            return Err(DeleteModelError::Syncing);
        }
        let root = store
            .lock()
            .expect("model store poisoned")
            .root()
            .to_path_buf();
        remove_model_dir(&root, model_id).await?;
        {
            let mut store = store.lock().expect("model store poisoned");
            store.remove(model_id);
            if let Err(err) = store.save() {
                tracing::warn!(%err, "failed to save model store after delete");
            }
        }
        self.installed
            .lock()
            .expect("installed models poisoned")
            .retain(|id| id != model_id);
        Ok(())
    }

    /// Queue a refreshed `DeviceStatus` frame for the router. Frames queued
    /// while offline are delivered after the next successful handshake.
    pub fn publish_status(&self) {
        self.status.publish(true);
    }
}

/// Delete a model directly from a model directory when no worker session is
/// running (so there is no active model or in-flight sync to guard against).
///
/// Opens `state.json` itself, removes the model's directory and record, and
/// saves the store. A stale `Syncing` record left by a killed process is
/// allowed to be removed here.
pub async fn delete_model_from_disk(
    model_dir: PathBuf,
    model_id: &str,
) -> Result<(), DeleteModelError> {
    if !bicycle_protocol::manifest::is_valid_id(model_id) {
        return Err(DeleteModelError::InvalidId);
    }
    if model_dir.as_os_str().is_empty() {
        return Err(DeleteModelError::NoStore);
    }
    let mut store = ModelStore::open(model_dir.clone(), 0)
        .map_err(|err| DeleteModelError::Io(err.to_string()))?;
    remove_model_dir(&model_dir, model_id).await?;
    store.remove(model_id);
    if let Err(err) = store.save() {
        tracing::warn!(%err, "failed to save model store after offline delete");
    }
    Ok(())
}

async fn remove_model_dir(root: &Path, model_id: &str) -> Result<(), DeleteModelError> {
    match tokio::fs::remove_dir_all(root.join(model_id)).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(DeleteModelError::Io(err.to_string())),
    }
}
