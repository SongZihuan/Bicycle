
use bicycle_router::control::nodes::registry::*;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

fn temp_file(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "bicycle-registry-{name}-{}-{nanos}.json",
        std::process::id()
    ))
}

fn entry(id: &str) -> DeviceEntry {
    DeviceEntry {
        id: id.into(),
        name: "Pixel 8".into(),
        fingerprint: "sha256:ab".into(),
        token: "secret".into(),
        platform: Some("android".into()),
        model: Some("Pixel 8".into()),
        os_version: Some("Android 14".into()),
        app_version: Some("0.1.0".into()),
        default_model: None,
        last_addr: None,
        last_seen: None,
        name_locked: false,
    }
}

#[test]
fn upsert_persist_reload_remove() {
    let path = temp_file("roundtrip");
    let mut registry = DeviceRegistry::load(path.clone()).unwrap();
    assert!(registry.is_empty());

    assert!(registry.upsert(entry("a")).is_none());
    assert_eq!(registry.upsert(entry("a")).unwrap().id, "a");
    registry.save().unwrap();

    let mut reloaded = DeviceRegistry::load(path.clone()).unwrap();
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded.get("a").unwrap().name, "Pixel 8");
    assert!(reloaded.remove("a").is_some());
    assert!(reloaded.is_empty());

    std::fs::remove_file(path).unwrap();
}
