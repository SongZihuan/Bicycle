
use bicycle_protocol::index::*;

#[test]
fn find_entry() {
    let index = RepoIndex::new(
        "2026-12-18T10:00:00Z",
        vec![IndexEntry {
            id: "a".into(),
            manifest_path: "models/a/manifest.json".into(),
        }],
    );
    assert_eq!(index.schema_version, 1);
    assert!(index.find("a").is_some());
    assert!(index.find("b").is_none());

    let json = serde_json::to_string(&index).unwrap();
    assert_eq!(serde_json::from_str::<RepoIndex>(&json).unwrap(), index);
}
