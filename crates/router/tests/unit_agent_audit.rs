//! Unit tests extracted from `src/` module `agent::audit`.
//! Source module: `agent::audit`

use bicycle_router::agent::audit::*;

#[tokio::test]
async fn entries_are_recorded_newest_first_and_truncated() {
    let log = AuditLog::open_in_memory().await.unwrap();
    let long = "字".repeat(MAX_OUTCOME_CHARS + 10);
    log.record("read_file", r#"{"path":"a"}"#, true, "内容", 12, Some("s1"))
        .await
        .unwrap();
    log.record("kb_search", "{}", false, &long, 34, None)
        .await
        .unwrap();

    let entries = log.list(10, 0).await.unwrap();
    assert_eq!(entries.len(), 2);
    // Newest first.
    assert_eq!(entries[0].tool, "kb_search");
    assert!(!entries[0].ok);
    assert_eq!(entries[0].outcome.chars().count(), MAX_OUTCOME_CHARS + 1);
    assert_eq!(entries[1].tool, "read_file");
    assert!(entries[1].ok);
    assert_eq!(entries[1].session_id.as_deref(), Some("s1"));

    assert_eq!(log.list(1, 1).await.unwrap()[0].tool, "read_file");
}

#[tokio::test]
async fn audit_shares_sessions_database_pool() {
    let store = bicycle_router::conversations::store::SessionStore::open_in_memory()
        .await
        .unwrap();
    let log = AuditLog::from_pool(store.pool());
    log.record("read_file", "{}", true, "ok", 3, Some("s1"))
        .await
        .unwrap();
    let session = store.create("m", "t").await.unwrap();
    assert_eq!(session.title, "t");
    assert_eq!(log.list(10, 0).await.unwrap().len(), 1);
}
