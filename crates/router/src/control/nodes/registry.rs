//! Registry of paired phones, persisted as `devices.json`.

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

/// One paired device.
///
/// `token` is the bearer token issued during QR pairing. It is stored in
/// plaintext for now; encrypting it with DPAPI/Keystore is tracked in
/// `docs/architecture.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEntry {
    pub id: String,
    pub name: String,
    /// SHA-256 fingerprint of the device TLS certificate.
    pub fingerprint: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Marketing model name reported in `Hello.caps`, e.g. `Pixel 8`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// OS version reported in `Hello.caps`, e.g. `Android 14 (SDK 34)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    /// Worker app version reported in `Hello.caps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// Model the phone runs by default (reported in `Hello.caps`), even while
    /// nothing is loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    /// The user renamed this device from the PC console. `Hello` must not
    /// overwrite the name with what the worker reports.
    #[serde(default, skip_serializing_if = "is_false")]
    pub name_locked: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug)]
pub struct DeviceRegistry {
    path: PathBuf,
    devices: BTreeMap<String, DeviceEntry>,
}

impl DeviceRegistry {
    /// Load the registry; a missing file yields an empty registry.
    pub fn load(path: PathBuf) -> Result<Self, RegistryError> {
        let devices = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(RegistryError::Json)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(RegistryError::Io(err)),
        };
        Ok(Self { path, devices })
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn get(&self, id: &str) -> Option<&DeviceEntry> {
        self.devices.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut DeviceEntry> {
        self.devices.get_mut(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &DeviceEntry> {
        self.devices.values()
    }

    pub fn len(&self) -> usize {
        self.devices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    /// Insert or replace an entry, returning the previous value.
    pub fn upsert(&mut self, entry: DeviceEntry) -> Option<DeviceEntry> {
        self.devices.insert(entry.id.clone(), entry)
    }

    pub fn remove(&mut self, id: &str) -> Option<DeviceEntry> {
        self.devices.remove(id)
    }

    /// Persist to disk (atomic replace, owner-only permissions).
    pub fn save(&self) -> Result<(), RegistryError> {
        let json = serde_json::to_string_pretty(&self.devices).map_err(RegistryError::Json)?;
        crate::private_file::write_private(&self.path, json.as_bytes())?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid registry json: {0}")]
    Json(#[from] serde_json::Error),
}
