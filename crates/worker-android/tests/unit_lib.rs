//! Unit tests extracted from `src/` module `crate root`.
//! Source module: `crate root`

use bicycle_protocol::v1::{Backend, RepoModels};
use bicycle_worker_android::*;
use bicycle_worker_core::engine::Engine;
use bicycle_worker_core::store::ModelStore;
use std::path::PathBuf;

#[test]
fn start_rejects_invalid_json() {
    assert!(start("not json").is_err());
}

#[test]
fn start_config_parses_the_device_registration_fields() {
    // Keep these names in sync with `DeviceInfo.collect` in Kotlin.
    let json = r#"{
            "endpoint": "http://127.0.0.1:1",
            "device_id": "phone-1",
            "client_name": "Pixel 8",
            "platform": "android",
            "os_version": "Android 14 (SDK 34)",
            "device_model": "Pixel 8",
            "manufacturer": "Google",
            "app_version": "0.1.0 (1)",
            "cpu_abi": "arm64-v8a",
            "ram_free_bytes": 1073741824,
            "disk_free_bytes": 2147483648,
            "max_context": 8192,
            "llama_cpp_build": "b6000",
            "backend": "vulkan",
            "default_model": "qwen2.5-7b"
        }"#;
    let config: StartConfig = serde_json::from_str(json).unwrap();
    assert_eq!(config.platform, "android");
    assert_eq!(config.os_version, "Android 14 (SDK 34)");
    assert_eq!(config.device_model, "Pixel 8");
    assert_eq!(config.manufacturer, "Google");
    assert_eq!(config.app_version, "0.1.0 (1)");
    assert_eq!(config.cpu_abi, "arm64-v8a");
    assert_eq!(config.ram_free_bytes, 1 << 30);
    assert_eq!(config.disk_free_bytes, 2 << 30);
    assert_eq!(config.max_context, 8192);
    assert_eq!(config.default_model, "qwen2.5-7b");
    assert_eq!(parse_backend(&config.backend), Backend::Vulkan);
    assert_eq!(parse_backend("cpu"), Backend::Cpu);
    assert_eq!(parse_backend("unknown"), Backend::Cpu);
}

#[test]
fn repo_status_json_carries_sources() {
    use bicycle_protocol::v1::{ModelSource, RepoModel};

    let repo = RepoModels {
        models: vec![RepoModel {
            id: "m1".into(),
            display_name: "Model 1".into(),
            quant: "Q4_K_M".into(),
            size_bytes: 10,
            n_ctx_max: 4096,
            n_ctx_default: 2048,
            downloaded: true,
            installed: false,
            download_state: "done".into(),
            download_error: String::new(),
            sources: vec![ModelSource {
                kind: "hf".into(),
                url: "https://example.com/m1.gguf".into(),
                priority: 1,
            }],
        }],
        error: String::new(),
    };
    let json = serde_json::to_value(RepoStatus::from_models(&repo)).unwrap();
    assert_eq!(json["models"][0]["id"], "m1");
    assert_eq!(json["models"][0]["downloaded"], true);
    assert_eq!(json["models"][0]["sources"][0]["kind"], "hf");
    assert_eq!(json["models"][0]["sources"][0]["priority"], 1);
}

fn temp_store(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("bicycle-jni-delete-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut store = ModelStore::open(dir.clone(), 1 << 30).unwrap();
    store.begin_sync("m1", 3, 1).unwrap();
    store.finish_sync("m1", 1).unwrap();
    store.set_active(Some("m1")).unwrap();
    store.save().unwrap();
    std::fs::create_dir_all(dir.join("m1")).unwrap();
    std::fs::write(dir.join("m1").join("model.gguf"), b"abc").unwrap();
    dir
}

#[test]
fn offline_delete_removes_files_and_state() {
    let dir = temp_store("offline");
    let json = delete_model_from_dir(dir.to_str().unwrap(), "m1");
    assert!(json.contains("\"ok\":true"), "{json}");
    assert!(!dir.join("m1").exists());
    let reopened = ModelStore::open(dir.clone(), 1 << 30).unwrap();
    assert!(reopened.get("m1").is_none());
    assert_eq!(reopened.active_model(), None);

    let bad = delete_model_from_dir(dir.to_str().unwrap(), "../escape");
    assert!(bad.contains("\"invalid_id\""), "{bad}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn delete_through_a_running_handle_reports_status() {
    let dir = temp_store("handle");
    let config = serde_json::json!({
        "endpoint": "http://127.0.0.1:1",
        "device_id": "phone-1",
        "model_dir": dir.to_str().unwrap(),
        "quota_bytes": 1 << 30,
        "mock": true,
    });
    let handle = start(&config.to_string()).unwrap();
    let json = delete_model_for_handle(handle, "m1");
    assert!(json.contains("\"ok\":true"), "{json}");
    assert!(!dir.join("m1").exists());
    assert!(
        serde_json::from_str::<serde_json::Value>(&delete_model_for_handle(999_999, "m1")).unwrap()
            ["code"]
            == "not_running"
    );
    if let Some(running) = HANDLES.lock().unwrap().remove(&handle) {
        running.task.abort();
    }
    let _ = std::fs::remove_dir_all(dir);
}
