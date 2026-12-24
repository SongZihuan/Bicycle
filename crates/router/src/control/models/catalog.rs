//! Model catalog file parsing and `catalog_version` refresh policy.

use std::path::Path;

use bicycle_protocol::manifest::ModelManifest;
use serde::Deserialize;

use super::repo::RepoError;

/// User-editable model catalog at the repository root.
pub const CATALOG_FILE: &str = "catalog.json";
/// Catalog shipped inside the binary; written to `<root>/catalog.json` on
/// first run (or version change) so the repository starts with usable data.
pub const DEFAULT_CATALOG: &str = include_str!("../../../assets/catalog.json");

/// Read `<root>/catalog.json` as JSON text.
///
/// The file is replaced with [`DEFAULT_CATALOG`] when it does not exist or when
/// its `catalog_version` differs from the built-in catalog's version. Bump
/// `catalog_version` in `assets/catalog.json` whenever editing the built-in
/// registry so existing repositories pick up the new file on their next start.
/// When versions match, the on-disk file is returned unchanged (local edits win).
pub fn read_or_refresh(root: &Path) -> Result<String, RepoError> {
    let path = root.join(CATALOG_FILE);
    let builtin_version = version(DEFAULT_CATALOG)?;
    let stale = if path.exists() {
        version(&std::fs::read_to_string(&path)?)? != builtin_version
    } else {
        true
    };
    if stale {
        std::fs::create_dir_all(root)?;
        std::fs::write(&path, DEFAULT_CATALOG)?;
    }
    Ok(std::fs::read_to_string(&path)?)
}

/// Parse catalog JSON (bare manifest array or `{"models": [...]}`).
pub fn parse(json: &str) -> Result<Vec<ModelManifest>, serde_json::Error> {
    let catalog: CatalogFile = serde_json::from_str(json)?;
    Ok(match catalog {
        CatalogFile::List(models) | CatalogFile::Wrapped { models } => models,
    })
}

/// Read the top-level `catalog_version` (0 when absent, e.g. legacy bare arrays).
fn version(json: &str) -> Result<u64, serde_json::Error> {
    let value: serde_json::Value = serde_json::from_str(json)?;
    Ok(value
        .get("catalog_version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0))
}

/// `catalog.json` accepts a bare array of manifests or `{"models": [...]}`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CatalogFile {
    List(Vec<ModelManifest>),
    Wrapped { models: Vec<ModelManifest> },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_catalog_classifies_chat_and_embedding_models() {
        let models = parse(DEFAULT_CATALOG).unwrap();
        assert_eq!(version(DEFAULT_CATALOG).unwrap(), 2);

        let chat: Vec<_> = models.iter().filter(|m| m.is_chat()).collect();
        let embedding: Vec<_> = models.iter().filter(|m| m.is_embedding()).collect();
        assert!(!chat.is_empty());
        assert!(!embedding.is_empty());
        assert_eq!(chat.len() + embedding.len(), models.len());

        assert!(
            chat.iter()
                .all(|m| serde_json::to_value(m).unwrap()["model_type"] == "chat")
        );
        assert!(
            embedding
                .iter()
                .all(|m| { serde_json::to_value(m).unwrap()["model_type"] == "embedding" })
        );
        assert!(models.iter().all(|m| m.validate().is_ok()));
    }
}
