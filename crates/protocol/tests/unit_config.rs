
use bicycle_protocol::config::*;

#[test]
fn documented_defaults() {
    let load = LoadConfig::default();
    assert_eq!(load.n_ctx, 8192);
    assert_eq!(load.kv_type, KvType::Q8_0);
    assert!(load.use_mmap);
    assert!(!load.use_mlock);

    let sampling = SamplingParams::default();
    assert_eq!(sampling.temperature, 0.7);
    assert_eq!(sampling.top_p, 0.95);
    assert_eq!(sampling.top_k, 40);
    assert_eq!(sampling.repeat_penalty, 1.1);
    sampling.validate().unwrap();
}

#[test]
fn rejects_invalid_sampling() {
    let bad = SamplingParams {
        temperature: 3.0,
        ..Default::default()
    };
    assert!(bad.validate().is_err());
    let bad = SamplingParams {
        top_k: 0,
        ..Default::default()
    };
    assert!(bad.validate().is_err());
    let bad = SamplingParams {
        max_tokens: 0,
        ..Default::default()
    };
    assert!(bad.validate().is_err());
}
