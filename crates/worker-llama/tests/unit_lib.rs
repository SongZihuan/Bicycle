//! Unit tests extracted from `src/` module `crate root`.
//! Source module: `crate root`

use bicycle_worker_llama::{Utf8Buffer, reusable_prefix};

use bicycle_worker_llama::*;

#[test]
fn utf8_buffer_joins_split_sequences() {
    let mut buffer = Utf8Buffer::default();
    // "你" = E4 BD A0, split across three tokens.
    assert_eq!(buffer.push(&[0xE4]), "");
    assert_eq!(buffer.push(&[0xBD]), "");
    assert_eq!(buffer.push(&[0xA0]), "你");
    assert_eq!(buffer.push(b" ok"), " ok");
}

#[test]
fn utf8_buffer_skips_invalid_bytes() {
    let mut buffer = Utf8Buffer::default();
    assert_eq!(buffer.push(&[0xFF, b'a']), "a");
}

#[test]
fn chat_templates_are_cached_by_text() {
    let mut cache = None;
    cached_template(&mut cache, "{{ bos_token }}").unwrap();
    assert_eq!(cache.as_ref().unwrap().0, "{{ bos_token }}");
    cached_template(&mut cache, "{{ eos_token }}").unwrap();
    assert_eq!(cache.as_ref().unwrap().0, "{{ eos_token }}");
    // A template that does not compile never replaces the good one.
    assert!(cached_template(&mut cache, "{% for %}").is_err());
    assert_eq!(cache.as_ref().unwrap().0, "{{ eos_token }}");
}

#[test]
fn resolved_tuning_is_reported_as_json() {
    let mut engine = LlamaEngine::new("/nonexistent");
    engine.active = Some("test-model".into());
    engine.resolved = Some(ResolvedTuning {
        auto: true,
        n_ctx: 4096,
        kv_type: KvCacheType::Q4_0,
        load_mode: ModelLoadMode::Mlock,
        n_gpu_layers: 0,
        n_threads: 4,
        n_threads_batch: 7,
        n_batch: 1024,
        n_ubatch: 256,
        budget_bytes: 6 * 1024 * 1024 * 1024,
    });

    let json: serde_json::Value =
        serde_json::from_str(&engine.resolved_tuning_json()).expect("valid JSON");
    assert_eq!(json["model_id"], "test-model");
    assert_eq!(json["auto"], true);
    assert_eq!(json["n_ctx"], 4096);
    assert_eq!(json["kv_type"], "q4_0");
    assert_eq!(json["load_mode"], "mlock");
    assert_eq!(json["n_threads"], 4);
    assert_eq!(json["n_threads_batch"], 7);
    assert_eq!(json["n_batch"], 1024);
    assert_eq!(json["n_ubatch"], 256);
    assert_eq!(json["budget_bytes"], 6u64 * 1024 * 1024 * 1024);
}

#[test]
fn resolved_tuning_is_empty_before_load() {
    let engine = LlamaEngine::new("/nonexistent");
    assert!(engine.resolved_tuning_json().is_empty());
}

#[test]
fn reusable_prefix_keeps_one_token_to_decode() {
    assert_eq!(reusable_prefix(&[1, 2, 3], &[]), 0, "cold cache");
    assert_eq!(reusable_prefix(&[1, 2, 3], &[1, 2]), 2, "cache is a prefix");
    assert_eq!(
        reusable_prefix(&[1, 9], &[1, 2, 3]),
        1,
        "stops at a mismatch"
    );
    assert_eq!(
        reusable_prefix(&[1, 2, 3], &[1, 2, 3, 4]),
        2,
        "full match still decodes the last token"
    );
    assert_eq!(reusable_prefix(&[7], &[7]), 0, "single token");
}
