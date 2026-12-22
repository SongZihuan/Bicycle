//! Unit tests extracted from `src/` module `conversations::store`.
//! Source module: `conversations::store`

use bicycle_router::conversations::store::*;
use sqlx::Row;

#[tokio::test]
async fn create_append_list_and_delete() {
    let store = SessionStore::open_in_memory().await.unwrap();
    let first = store.create("model-a", "Hello world").await.unwrap();
    assert_eq!(first.title, "Hello world");
    assert_eq!(first.message_count, 0);

    assert!(store.append(&first.id, "user", "hi").await.unwrap());
    assert!(store.append(&first.id, "assistant", "hello").await.unwrap());
    assert!(!store.append("unknown", "user", "lost").await.unwrap());

    let messages = store.messages(&first.id).await.unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[1].content, "hello");

    let second = store.create("model-b", "Second").await.unwrap();
    let list = store.list().await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, second.id, "most recently updated first");
    assert_eq!(list[1].message_count, 2);

    assert!(store.delete(&first.id).await.unwrap());
    assert!(
        store.messages(&first.id).await.unwrap().is_empty(),
        "messages cascade"
    );
    assert!(!store.delete(&first.id).await.unwrap());
    assert_eq!(store.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn ensure_keeps_title_and_refreshes_model() {
    let store = SessionStore::open_in_memory().await.unwrap();
    let session = store.create("model-a", "Keep me").await.unwrap();
    store
        .ensure(&session.id, "model-b", "ignored")
        .await
        .unwrap();
    let reloaded = store.get(&session.id).await.unwrap().unwrap();
    assert_eq!(reloaded.title, "Keep me");
    assert_eq!(reloaded.model_id, "model-b");
}

#[tokio::test]
async fn rename_and_title_truncation() {
    let store = SessionStore::open_in_memory().await.unwrap();
    let session = store.create("m", "").await.unwrap();
    assert_eq!(session.title, DEFAULT_TITLE);

    assert!(store.rename(&session.id, "New name").await.unwrap());
    assert_eq!(
        store.get(&session.id).await.unwrap().unwrap().title,
        "New name"
    );
    assert!(!store.rename("missing", "x").await.unwrap());

    let long = "a".repeat(TITLE_MAX_CHARS + 10);
    let title = truncate_title(&long);
    assert_eq!(title.chars().count(), TITLE_MAX_CHARS + 1);
    assert!(title.ends_with('…'));
}

#[tokio::test]
async fn workspace_lives_in_session_metadata() {
    let store = SessionStore::open_in_memory().await.unwrap();
    let session = store.create("m", "对话").await.unwrap();
    assert_eq!(session.workspace, "");

    assert!(store.set_workspace(&session.id, "project-a").await.unwrap());
    assert_eq!(
        store.get(&session.id).await.unwrap().unwrap().workspace,
        "project-a"
    );
    assert_eq!(store.list().await.unwrap()[0].workspace, "project-a");

    // Clearing removes the key again.
    assert!(store.set_workspace(&session.id, "").await.unwrap());
    assert_eq!(store.get(&session.id).await.unwrap().unwrap().workspace, "");
    assert!(!store.set_workspace("missing", "x").await.unwrap());
}

#[tokio::test]
async fn message_metadata_and_auto_title() {
    let store = SessionStore::open_in_memory().await.unwrap();
    let session = store.create("m", DEFAULT_TITLE).await.unwrap();
    let meta = MessageMeta {
        model_id: Some("m".into()),
        device_id: Some("phone-1".into()),
        prompt_tokens: Some(3),
        completion_tokens: Some(2),
        finish_reason: Some("stop".into()),
        error: None,
    };

    let id = store
        .append_with(
            &session.id,
            "user",
            "第一个问题",
            MessageStatus::Complete,
            &MessageMeta::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(id > 0);
    assert_eq!(
        store.get(&session.id).await.unwrap().unwrap().title,
        "第一个问题"
    );

    store
        .append_with(
            &session.id,
            "assistant",
            "回答",
            MessageStatus::Partial,
            &meta,
        )
        .await
        .unwrap();
    let messages = store.messages(&session.id).await.unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].status, MessageStatus::Partial);
    assert_eq!(messages[1].prompt_tokens, Some(3));
    assert_eq!(messages[1].device_id.as_deref(), Some("phone-1"));

    // Only complete messages are replayed into the next prompt.
    let history = store.history(&session.id, 10).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].content, "第一个问题");

    // Unknown session: nothing is written.
    assert_eq!(
        store
            .append_with(
                "missing",
                "user",
                "x",
                MessageStatus::Complete,
                &MessageMeta::default()
            )
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn session_and_message_pagination() {
    let store = SessionStore::open_in_memory().await.unwrap();
    for i in 0..5 {
        let session = store.create("m", &format!("s{i}")).await.unwrap();
        store
            .append(&session.id, "user", &format!("m{i}"))
            .await
            .unwrap();
    }

    let first = store.list_page(2, None, None).await.unwrap();
    assert_eq!(first.sessions.len(), 2);
    let cursor = first.next_cursor.expect("more pages");
    let second = store.list_page(2, Some(&cursor), None).await.unwrap();
    assert_eq!(second.sessions.len(), 2);
    assert!(
        second
            .sessions
            .iter()
            .all(|s| !first.sessions.iter().any(|f| f.id == s.id)),
        "pages do not overlap"
    );

    let found = store.list_page(10, None, Some("s3")).await.unwrap();
    assert_eq!(found.sessions.len(), 1);
    assert_eq!(found.sessions[0].title, "s3");

    let session = store.create("m", "long").await.unwrap();
    for i in 0..5 {
        store
            .append(&session.id, "user", &format!("msg{i}"))
            .await
            .unwrap();
    }
    let page = store.messages_page(&session.id, None, 2).await.unwrap();
    assert_eq!(page.messages.len(), 2);
    assert_eq!(page.messages[1].content, "msg4");
    let older = store
        .messages_page(&session.id, page.next_before, 10)
        .await
        .unwrap();
    assert_eq!(older.messages.len(), 3);
    assert_eq!(older.messages[0].content, "msg0");
    assert_eq!(older.next_before, None);
}
