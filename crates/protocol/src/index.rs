//! Repository index: the catalog the router serves and phones sync from.

use serde::{Deserialize, Serialize};

/// `index.json` at the root of the PC model repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoIndex {
    pub schema_version: u32,
    /// RFC 3339 timestamp of the last regeneration.
    pub generated_at: String,
    pub models: Vec<IndexEntry>,
}

/// One model listed in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub id: String,
    /// Repository-relative path, e.g. `models/<id>/manifest.json`.
    pub manifest_path: String,
}

impl RepoIndex {
    pub fn new(generated_at: impl Into<String>, models: Vec<IndexEntry>) -> Self {
        Self {
            schema_version: crate::version::MANIFEST_SCHEMA_VERSION,
            generated_at: generated_at.into(),
            models,
        }
    }

    pub fn find(&self, id: &str) -> Option<&IndexEntry> {
        self.models.iter().find(|entry| entry.id == id)
    }
}
