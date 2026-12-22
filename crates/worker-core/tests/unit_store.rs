//! Unit tests extracted from `src/` module `store`.
//! Source module: `store`

use bicycle_worker_core::store::*;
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
