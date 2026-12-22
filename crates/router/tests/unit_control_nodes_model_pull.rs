//! Unit tests extracted from `src/` module `control::nodes::model_pull`.
//! Source module: `control::nodes::model_pull`

use bicycle_protocol::manifest::ModelManifest;
use bicycle_router::control::nodes::model_pull::repo_sources;

#[test]
fn repo_sources_are_sorted_and_named() {
    let manifest: ModelManifest = serde_json::from_value(serde_json::json!({
        "id": "m1",
        "display_name": "Model 1",
        "file": "m1.gguf",
        "size_bytes": 10,
        "sha256": "0".repeat(64),
        "n_ctx_max": 4096,
        "sources": [
            { "kind": "hf", "url": "https://example.com/m1.gguf", "priority": 2 },
            { "kind": "lan", "url": "http://pc.local:8080/m1.gguf", "priority": 0 },
            { "kind": "local", "url": "D:/models/m1.gguf", "priority": 1 }
        ]
    }))
    .unwrap();
    let sources = repo_sources(&manifest);
    let kinds: Vec<_> = sources.iter().map(|source| source.kind.as_str()).collect();
    assert_eq!(kinds, ["lan", "local", "hf"]);
    assert_eq!(sources[0].url, "http://pc.local:8080/m1.gguf");
    assert_eq!(sources[0].priority, 0);
}
