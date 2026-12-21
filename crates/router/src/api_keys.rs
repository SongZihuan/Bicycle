//! Client API keys for the OpenAI-compatible surface.
//!
//! Keys are minted locally (`sk-bicycle-...`), shown once, and only their
//! SHA-256 hash is persisted in `api_keys.json`. Each key carries a name,
//! optional scopes and expiry, and is revocable from the desktop UI.
//!
//! The router also keeps accepting the legacy single key from `config.toml`
//! (`[api] key` or `auth_token`); stored keys are additive.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::pairing::constant_time_eq;
use bicycle_protocol::time;

pub const API_KEYS_FILE: &str = "api_keys.json";
/// Prefix of every minted secret.
pub const KEY_PREFIX: &str = "sk-bicycle-";
/// Entropy of a key, in bytes (hex-encoded after the prefix).
pub const KEY_BYTES: usize = 32;
/// How often last-used timestamps may hit the disk, in seconds.
const LAST_USED_SAVE_INTERVAL: u64 = 60;

pub const SCOPE_INFERENCE: &str = "inference";
pub const SCOPE_CONVERSATIONS: &str = "conversations";
pub const SCOPE_FILES: &str = "files";
/// Scopes a key may be limited to. An empty scope list means all of them.
pub const ALL_SCOPES: &[&str] = &[SCOPE_INFERENCE, SCOPE_CONVERSATIONS, SCOPE_FILES];

/// What an accepted key is allowed to do, attached to the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiPrincipal {
    pub key_id: String,
    pub name: String,
    /// Empty means unrestricted.
    pub scopes: Vec<String>,
}

impl ApiPrincipal {
    /// Unrestricted principal for the legacy configured key.
    pub fn legacy() -> Self {
        Self {
            key_id: "legacy".into(),
            name: "configured key".into(),
            scopes: Vec::new(),
        }
    }

    pub fn allows(&self, scope: &str) -> bool {
        self.scopes.is_empty() || self.scopes.iter().any(|s| s == scope)
    }
}

/// One key as shown by the management API (never includes the secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyView {
    pub id: String,
    pub name: String,
    /// First characters of the key, for recognizing it.
    pub prefix: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub enabled: bool,
}

/// Persisted record: the hash is the only trace of the secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiKeyRecord {
    id: String,
    name: String,
    prefix: String,
    hash: String,
    created_at: u64,
    #[serde(default)]
    last_used_at: Option<u64>,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
}

fn default_enabled() -> bool {
    true
}

impl ApiKeyRecord {
    fn view(&self) -> ApiKeyView {
        ApiKeyView {
            id: self.id.clone(),
            name: self.name.clone(),
            prefix: self.prefix.clone(),
            created_at: self.created_at,
            last_used_at: self.last_used_at,
            expires_at: self.expires_at,
            scopes: self.scopes.clone(),
            enabled: self.enabled,
        }
    }

    fn active_at(&self, now: u64) -> bool {
        self.enabled && self.expires_at.is_none_or(|expires| expires > now)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeysFile {
    schema_version: u32,
    /// Set on the first minted key and kept afterwards: deleting the last key
    /// must not silently reopen the API.
    #[serde(default)]
    require_auth: bool,
    #[serde(default)]
    keys: Vec<ApiKeyRecord>,
}

impl Default for KeysFile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            require_auth: false,
            keys: Vec::new(),
        }
    }
}

/// Request body of `POST /control/api-keys`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateKeyRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    #[serde(default)]
    pub expires_at: Option<u64>,
}

/// Request body of `PATCH /control/api-keys/{id}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateKeyRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub expires_at: Option<Option<u64>>,
}

/// A freshly minted key: the view plus the secret, returned exactly once.
#[derive(Debug, Clone, Serialize)]
pub struct CreatedKey {
    #[serde(flatten)]
    pub key: ApiKeyView,
    pub secret: String,
}

/// Thread-safe, file-backed key store.
#[derive(Debug)]
pub struct ApiKeyStore {
    path: PathBuf,
    file: Mutex<KeysFile>,
    last_used_saved: AtomicU64,
}

impl ApiKeyStore {
    /// Load `api_keys.json`, creating an empty store when it does not exist.
    pub fn load_or_create(data_dir: &Path) -> Result<Self, ApiKeyError> {
        let path = data_dir.join(API_KEYS_FILE);
        let mut file = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => KeysFile::default(),
            Err(err) => return Err(err.into()),
        };
        // Files written before `require_auth` existed still imply it.
        file.require_auth |= !file.keys.is_empty();
        let store = Self {
            path,
            file: Mutex::new(file),
            last_used_saved: AtomicU64::new(0),
        };
        if !store.path.exists() {
            let guard = store.lock();
            store.save_locked(&guard)?;
        }
        Ok(store)
    }

    /// Ephemeral store for tests.
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            file: Mutex::new(KeysFile::default()),
            last_used_saved: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, KeysFile> {
        self.file.lock().expect("api key store poisoned")
    }

    /// Whether `/v1` may run without a key: no stored key and none ever
    /// created. The legacy configured key is handled by the caller.
    pub fn allows_anonymous(&self) -> bool {
        let file = self.lock();
        file.keys.is_empty() && !file.require_auth
    }

    /// Check a bearer secret. On success, records its use (debounced write).
    pub fn verify(&self, secret: &str) -> Option<ApiPrincipal> {
        if secret.is_empty() {
            return None;
        }
        let hash = hash_secret(secret);
        let now = time::now_unix();
        let principal = {
            let mut file = self.lock();
            let record = file
                .keys
                .iter_mut()
                .find(|key| constant_time_eq(&key.hash, &hash))?;
            if !record.active_at(now) {
                return None;
            }
            record.last_used_at = Some(now);
            ApiPrincipal {
                key_id: record.id.clone(),
                name: record.name.clone(),
                scopes: record.scopes.clone(),
            }
        };

        // A request burst must not rewrite the file every time.
        let last = self.last_used_saved.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= LAST_USED_SAVE_INTERVAL
            && self
                .last_used_saved
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let file = self.lock();
            if let Err(err) = self.save_locked(&file) {
                tracing::warn!(%err, "cannot save api key usage");
            }
        }
        Some(principal)
    }

    pub fn list(&self) -> Vec<ApiKeyView> {
        self.lock().keys.iter().map(ApiKeyRecord::view).collect()
    }

    pub fn get(&self, id: &str) -> Option<ApiKeyView> {
        self.lock()
            .keys
            .iter()
            .find(|key| key.id == id)
            .map(ApiKeyRecord::view)
    }

    /// Mint a key. The returned secret is never recoverable afterwards.
    pub fn create(&self, request: &CreateKeyRequest) -> Result<CreatedKey, ApiKeyError> {
        let scopes = normalize_scopes(request.scopes.clone())?;
        let secret = new_secret();
        let record = ApiKeyRecord {
            id: new_key_id(),
            name: request
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or("default")
                .to_owned(),
            prefix: display_prefix(&secret),
            hash: hash_secret(&secret),
            created_at: time::now_unix(),
            last_used_at: None,
            expires_at: request.expires_at,
            scopes,
            enabled: true,
        };
        let view = record.view();
        let mut file = self.lock();
        file.require_auth = true;
        file.keys.push(record);
        self.save_locked(&file)?;
        Ok(CreatedKey { key: view, secret })
    }

    pub fn update(
        &self,
        id: &str,
        request: &UpdateKeyRequest,
    ) -> Result<Option<ApiKeyView>, ApiKeyError> {
        let mut file = self.lock();
        let Some(record) = file.keys.iter_mut().find(|key| key.id == id) else {
            return Ok(None);
        };
        if let Some(name) = &request.name {
            let name = name.trim();
            if !name.is_empty() {
                record.name = name.to_owned();
            }
        }
        if let Some(scopes) = &request.scopes {
            record.scopes = normalize_scopes(Some(scopes.clone()))?;
        }
        if let Some(enabled) = request.enabled {
            record.enabled = enabled;
        }
        if let Some(expires_at) = request.expires_at {
            record.expires_at = expires_at;
        }
        let view = record.view();
        self.save_locked(&file)?;
        Ok(Some(view))
    }

    pub fn delete(&self, id: &str) -> Result<bool, ApiKeyError> {
        let mut file = self.lock();
        let before = file.keys.len();
        file.keys.retain(|key| key.id != id);
        let deleted = file.keys.len() != before;
        if deleted {
            self.save_locked(&file)?;
        }
        Ok(deleted)
    }

    /// Replace a key's secret, keeping its settings. The old secret stops
    /// working immediately.
    pub fn rotate(&self, id: &str) -> Result<Option<CreatedKey>, ApiKeyError> {
        let secret = new_secret();
        let mut file = self.lock();
        let Some(record) = file.keys.iter_mut().find(|key| key.id == id) else {
            return Ok(None);
        };
        record.hash = hash_secret(&secret);
        record.prefix = display_prefix(&secret);
        record.last_used_at = None;
        let view = record.view();
        self.save_locked(&file)?;
        Ok(Some(CreatedKey { key: view, secret }))
    }

    fn save_locked(&self, file: &KeysFile) -> Result<(), ApiKeyError> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(file)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        // Windows rename does not replace an existing file.
        if self.path.exists() {
            std::fs::remove_file(&self.path)?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// Validate and de-duplicate scopes; `None`/empty means unrestricted.
pub fn normalize_scopes(scopes: Option<Vec<String>>) -> Result<Vec<String>, ApiKeyError> {
    let Some(scopes) = scopes else {
        return Ok(Vec::new());
    };
    let mut out: Vec<String> = Vec::new();
    for scope in scopes {
        let scope = scope.trim().to_owned();
        if scope.is_empty() {
            continue;
        }
        if !ALL_SCOPES.contains(&scope.as_str()) {
            return Err(ApiKeyError::UnknownScope(scope));
        }
        if !out.contains(&scope) {
            out.push(scope);
        }
    }
    Ok(out)
}

fn new_secret() -> String {
    format!("{KEY_PREFIX}{}", crate::pairing::random_hex(KEY_BYTES))
}

fn display_prefix(secret: &str) -> String {
    let keep = KEY_PREFIX.len() + 6;
    let head: String = secret.chars().take(keep).collect();
    format!("{head}…")
}

fn new_key_id() -> String {
    format!("key_{}", crate::pairing::random_hex(8))
}

/// Hex-encoded SHA-256 of a secret.
pub fn hash_secret(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Debug, thiserror::Error)]
pub enum ApiKeyError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid api key json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unknown scope {0:?}; expected one of inference, conversations, files")]
    UnknownScope(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_key_verifies_and_is_hashed_on_disk() {
        let store = ApiKeyStore::in_memory();
        let created = store
            .create(&CreateKeyRequest {
                name: Some("laptop".into()),
                ..CreateKeyRequest::default()
            })
            .unwrap();
        assert!(created.secret.starts_with(KEY_PREFIX));
        assert_eq!(created.key.name, "laptop");
        assert!(created.key.prefix.ends_with('…'));

        assert!(!store.allows_anonymous(), "minting a key locks the API");
        let principal = store.verify(&created.secret).expect("valid key");
        assert_eq!(principal.key_id, created.key.id);
        assert!(principal.allows(SCOPE_INFERENCE));
        assert!(store.verify("sk-bicycle-wrong").is_none());
        assert!(store.verify(&format!("{}x", created.secret)).is_none());

        let json = serde_json::to_string(&*store.lock()).unwrap();
        assert!(
            !json.contains(&created.secret),
            "the secret is never stored"
        );
        assert!(json.contains(&hash_secret(&created.secret)));
    }

    #[test]
    fn scopes_are_enforced_per_key() {
        let store = ApiKeyStore::in_memory();
        let created = store
            .create(&CreateKeyRequest {
                scopes: Some(vec![SCOPE_CONVERSATIONS.into()]),
                ..CreateKeyRequest::default()
            })
            .unwrap();
        let principal = store.verify(&created.secret).unwrap();
        assert!(principal.allows(SCOPE_CONVERSATIONS));
        assert!(!principal.allows(SCOPE_INFERENCE));

        assert!(matches!(
            store.create(&CreateKeyRequest {
                scopes: Some(vec!["admin".into()]),
                ..CreateKeyRequest::default()
            }),
            Err(ApiKeyError::UnknownScope(_))
        ));
    }

    #[test]
    fn disabled_expired_and_deleted_keys_fail() {
        let store = ApiKeyStore::in_memory();
        let created = store
            .create(&CreateKeyRequest {
                expires_at: Some(time::now_unix() + 1000),
                ..CreateKeyRequest::default()
            })
            .unwrap();
        assert!(store.verify(&created.secret).is_some());

        store
            .update(
                &created.key.id,
                &UpdateKeyRequest {
                    enabled: Some(false),
                    ..UpdateKeyRequest::default()
                },
            )
            .unwrap();
        assert!(store.verify(&created.secret).is_none());

        store
            .update(
                &created.key.id,
                &UpdateKeyRequest {
                    enabled: Some(true),
                    expires_at: Some(Some(1)),
                    ..UpdateKeyRequest::default()
                },
            )
            .unwrap();
        assert!(store.verify(&created.secret).is_none(), "expired");

        assert!(store.delete(&created.key.id).unwrap());
        assert!(store.verify(&created.secret).is_none());
        assert!(!store.delete(&created.key.id).unwrap());
        // Deleting the last key does not silently reopen the API.
        assert!(!store.allows_anonymous());
    }

    #[test]
    fn rotation_invalidates_the_old_secret() {
        let store = ApiKeyStore::in_memory();
        let created = store.create(&CreateKeyRequest::default()).unwrap();
        let rotated = store.rotate(&created.key.id).unwrap().unwrap();
        assert_ne!(rotated.secret, created.secret);
        assert!(store.verify(&created.secret).is_none());
        assert!(store.verify(&rotated.secret).is_some());
        assert!(store.rotate("missing").unwrap().is_none());
    }

    #[test]
    fn persists_across_reloads() {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-api-keys-{}-{}",
            std::process::id(),
            time::now_unix()
        ));
        let store = ApiKeyStore::load_or_create(&dir).unwrap();
        let created = store.create(&CreateKeyRequest::default()).unwrap();
        drop(store);

        let reloaded = ApiKeyStore::load_or_create(&dir).unwrap();
        assert_eq!(reloaded.list().len(), 1);
        assert!(reloaded.verify(&created.secret).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
