//! Persistent chat history (SQLite).
//!
//! History lives on the PC (docs/architecture.md D6): the phone only keeps a
//! throwaway KV cache. Schema mirrors docs/worker-protocol.md appendix B.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

pub const DB_FILE: &str = "sessions.db";
/// Longest stored title, in characters.
pub const TITLE_MAX_CHARS: usize = 60;
/// Title used when the first message is empty.
pub const DEFAULT_TITLE: &str = "新对话";
/// Schema version stored in `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id          TEXT PRIMARY KEY,
    model_id    TEXT NOT NULL,
    title       TEXT NOT NULL,
    metadata    TEXT NOT NULL DEFAULT '{}',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS messages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    role        TEXT NOT NULL,
    content     TEXT NOT NULL,
    token_count INTEGER,
    created_at  INTEGER NOT NULL,
    status      TEXT NOT NULL DEFAULT 'complete',
    model_id    TEXT,
    device_id   TEXT,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    finish_reason TEXT,
    error       TEXT
);

CREATE INDEX IF NOT EXISTS messages_by_session ON messages(session_id, id);
CREATE INDEX IF NOT EXISTS sessions_by_updated ON sessions(updated_at DESC, id DESC);
"#;

/// Columns added to `sessions` after the first release.
const SESSION_COLUMNS: &[(&str, &str)] = &[("metadata", "TEXT NOT NULL DEFAULT '{}'")];

/// Columns added after the first release; existing databases get them through
/// [`migrate`].
const MESSAGE_COLUMNS: &[(&str, &str)] = &[
    ("status", "TEXT NOT NULL DEFAULT 'complete'"),
    ("model_id", "TEXT"),
    ("device_id", "TEXT"),
    ("prompt_tokens", "INTEGER"),
    ("completion_tokens", "INTEGER"),
    ("finish_reason", "TEXT"),
    ("error", "TEXT"),
];

/// One conversation, without its messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub model_id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub message_count: i64,
}

/// How a stored message ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    /// The generation finished normally (or it is a user message).
    Complete,
    /// The client went away; the text is what had been emitted so far.
    Partial,
    /// The worker failed or timed out.
    Error,
}

impl MessageStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Error => "error",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "partial" => Self::Partial,
            "error" => Self::Error,
            _ => Self::Complete,
        }
    }
}

/// Extra facts about one message; every field is optional.
#[derive(Debug, Clone, Default)]
pub struct MessageMeta {
    pub model_id: Option<String>,
    pub device_id: Option<String>,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub finish_reason: Option<String>,
    pub error: Option<String>,
}

/// One stored message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredMessage {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub status: MessageStatus,
    pub model_id: Option<String>,
    pub device_id: Option<String>,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub finish_reason: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
}

/// One page of sessions, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionPage {
    pub sessions: Vec<SessionSummary>,
    /// Pass as `cursor` to fetch the next page; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// One page of messages, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessagePage {
    pub messages: Vec<StoredMessage>,
    /// Pass as `before` to fetch older messages; `None` when exhausted.
    pub next_before: Option<i64>,
}

/// SQLite-backed session history.
///
/// The connection is serialized behind a mutex; statements are short and all
/// callers are local, so this is never held across an await.
#[derive(Debug)]
pub struct SessionStore {
    conn: Mutex<Connection>,
    /// Last timestamp handed out; keeps ordering strict within one millisecond.
    last_ms: AtomicI64,
}

impl SessionStore {
    /// Open (and migrate) the database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Self::from_connection(Connection::open(path)?)
    }

    /// Ephemeral store for tests.
    pub fn open_in_memory() -> Result<Self, SessionError> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> Result<Self, SessionError> {
        // WAL returns a row, so it must be queried instead of executed.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        // WAL + NORMAL is crash-safe for the app and avoids one fsync per
        // message write; only a power loss can drop the last commits.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Wait for a concurrent writer instead of failing with SQLITE_BUSY.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            last_ms: AtomicI64::new(now_ms()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("session store poisoned")
    }

    /// Strictly increasing wall-clock milliseconds, so writes that land in the
    /// same millisecond still sort deterministically (most recent first).
    fn next_ms(&self) -> i64 {
        let now = now_ms();
        let mut last = self.last_ms.load(Ordering::Relaxed);
        loop {
            let next = now.max(last + 1);
            match self.last_ms.compare_exchange_weak(
                last,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => last = actual,
            }
        }
    }

    /// Create a session with a fresh id.
    pub fn create(&self, model_id: &str, title: &str) -> Result<SessionSummary, SessionError> {
        let id = new_session_id();
        self.ensure(&id, model_id, title)?;
        self.get(&id)?.ok_or(SessionError::Missing(id))
    }

    /// Insert the session if missing; refresh its model and timestamp but
    /// keep the existing title.
    pub fn ensure(&self, id: &str, model_id: &str, title: &str) -> Result<(), SessionError> {
        let now = self.next_ms();
        self.lock().execute(
            "INSERT INTO sessions (id, model_id, title, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
                 model_id = excluded.model_id,
                 updated_at = excluded.updated_at",
            params![id, model_id, truncate_title(title), now],
        )?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<SessionSummary>, SessionError> {
        let conn = self.lock();
        Ok(conn
            .prepare_cached(
                "SELECT s.id, s.title, s.model_id, s.created_at, s.updated_at,
                        (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
                 FROM sessions s
                 WHERE s.id = ?1",
            )?
            .query_row(params![id], row_to_summary)
            .optional()?)
    }

    /// Every session, most recently updated first.
    pub fn list(&self) -> Result<Vec<SessionSummary>, SessionError> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT s.id, s.title, s.model_id, s.created_at, s.updated_at,
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
             FROM sessions s
             ORDER BY s.updated_at DESC, s.id",
        )?;
        let rows = stmt.query_map([], row_to_summary)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Messages of one session, in insertion order.
    pub fn messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, SessionError> {
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT id, role, content, status, model_id, device_id,
                    prompt_tokens, completion_tokens, finish_reason, error, created_at
             FROM messages WHERE session_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![session_id], row_to_message)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// The most recent complete messages, oldest first, for prompt replay.
    ///
    /// Partial and failed assistant replies are skipped: they were never fully
    /// seen by the user and would poison the next prompt.
    pub fn history(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, SessionError> {
        let limit = limit.max(1);
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT id, role, content, status, model_id, device_id,
                    prompt_tokens, completion_tokens, finish_reason, error, created_at
             FROM messages
             WHERE session_id = ?1 AND status = 'complete'
             ORDER BY id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![session_id, limit as i64], row_to_message)?;
        let mut messages: Vec<StoredMessage> = rows.collect::<Result<_, _>>()?;
        messages.reverse();
        Ok(messages)
    }

    /// Append a plain message; returns `false` when the session does not exist.
    pub fn append(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<bool, SessionError> {
        Ok(self
            .append_with(
                session_id,
                role,
                content,
                MessageStatus::Complete,
                &MessageMeta::default(),
            )?
            .is_some())
    }

    /// Append a message with status and metadata; returns its row id, or
    /// `None` when the session does not exist.
    ///
    /// A session still carrying the default title is titled from its first
    /// user message.
    pub fn append_with(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        status: MessageStatus,
        meta: &MessageMeta,
    ) -> Result<Option<i64>, SessionError> {
        let now = self.next_ms();
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let inserted = tx.execute(
            "INSERT INTO messages
                 (session_id, role, content, status, model_id, device_id,
                  prompt_tokens, completion_tokens, finish_reason, error, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11
             WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?1)",
            params![
                session_id,
                role,
                content,
                status.as_str(),
                meta.model_id,
                meta.device_id,
                meta.prompt_tokens.map(i64::from),
                meta.completion_tokens.map(i64::from),
                meta.finish_reason,
                meta.error,
                now,
            ],
        )?;
        let id = (inserted > 0).then(|| tx.last_insert_rowid());
        if inserted > 0 {
            let title = (role == "user").then(|| truncate_title(content));
            tx.execute(
                "UPDATE sessions SET
                     updated_at = ?2,
                     title = CASE WHEN title = ?3 AND ?4 IS NOT NULL THEN ?4 ELSE title END
                 WHERE id = ?1",
                params![session_id, now, DEFAULT_TITLE, title],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// Conversation metadata (JSON object), `None` when the session is gone.
    pub fn metadata(&self, id: &str) -> Result<Option<serde_json::Value>, SessionError> {
        let text: Option<String> = self
            .lock()
            .query_row(
                "SELECT metadata FROM sessions WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(text.map(|text| serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}))))
    }

    /// Replace a session's metadata; returns `false` when it does not exist.
    pub fn set_metadata(
        &self,
        id: &str,
        metadata: &serde_json::Value,
    ) -> Result<bool, SessionError> {
        let text = serde_json::to_string(metadata).unwrap_or_else(|_| "{}".into());
        let changed = self.lock().execute(
            "UPDATE sessions SET metadata = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, text, self.next_ms()],
        )?;
        Ok(changed > 0)
    }

    /// One message of one session.
    pub fn message(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> Result<Option<StoredMessage>, SessionError> {
        Ok(self
            .lock()
            .query_row(
                "SELECT id, role, content, status, model_id, device_id,
                        prompt_tokens, completion_tokens, finish_reason, error, created_at
                 FROM messages WHERE session_id = ?1 AND id = ?2",
                params![session_id, message_id],
                row_to_message,
            )
            .optional()?)
    }

    /// Delete one message; returns `false` when it is not there.
    pub fn delete_message(&self, session_id: &str, message_id: i64) -> Result<bool, SessionError> {
        let changed = self.lock().execute(
            "DELETE FROM messages WHERE session_id = ?1 AND id = ?2",
            params![session_id, message_id],
        )?;
        Ok(changed > 0)
    }

    /// Change the model a session is bound to.
    pub fn set_model(&self, id: &str, model_id: &str) -> Result<bool, SessionError> {
        let changed = self.lock().execute(
            "UPDATE sessions SET model_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, model_id, self.next_ms()],
        )?;
        Ok(changed > 0)
    }

    /// Keyset page of sessions, newest first.
    ///
    /// `cursor` is the id of the last session of the previous page; `query`
    /// filters titles (substring, case-sensitive like SQLite `instr`).
    pub fn list_page(
        &self,
        limit: usize,
        cursor: Option<&str>,
        query: Option<&str>,
    ) -> Result<SessionPage, SessionError> {
        self.list_page_ordered(limit, cursor, query, false)
    }

    /// Keyset page of sessions in either direction.
    ///
    /// `ascending` flips both the walk direction and the row order; the
    /// cursor is always the id of the last session of the previous page.
    pub fn list_page_ordered(
        &self,
        limit: usize,
        cursor: Option<&str>,
        query: Option<&str>,
        ascending: bool,
    ) -> Result<SessionPage, SessionError> {
        let limit = limit.max(1);
        let conn = self.lock();
        let cursor_key: Option<(i64, String)> = match cursor {
            Some(id) => conn
                .query_row(
                    "SELECT updated_at, id FROM sessions WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?,
            None => None,
        };
        let (cursor_updated, cursor_id) = match &cursor_key {
            Some((updated, id)) => (Some(*updated), Some(id.as_str())),
            None => (None, None),
        };

        // Same query in both directions, with the comparisons flipped.
        let (walk, order) = if ascending {
            (
                "s.updated_at > ?2 OR (s.updated_at = ?2 AND s.id > ?3)",
                "s.updated_at ASC, s.id ASC",
            )
        } else {
            (
                "s.updated_at < ?2 OR (s.updated_at = ?2 AND s.id < ?3)",
                "s.updated_at DESC, s.id DESC",
            )
        };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT s.id, s.title, s.model_id, s.created_at, s.updated_at,
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
             FROM sessions s
             WHERE (?1 = '' OR instr(s.title, ?1) > 0)
               AND (?2 IS NULL OR {walk})
             ORDER BY {order}
             LIMIT ?4"
        ))?;
        let query = query.unwrap_or("");
        let rows = stmt.query_map(
            params![query, cursor_updated, cursor_id, limit as i64],
            row_to_summary,
        )?;
        let sessions: Vec<SessionSummary> = rows.collect::<Result<_, _>>()?;
        let next_cursor = (sessions.len() == limit).then(|| {
            sessions
                .last()
                .expect("non-empty page has a last session")
                .id
                .clone()
        });
        Ok(SessionPage {
            sessions,
            next_cursor,
        })
    }

    /// One page of a session's messages, oldest first.
    ///
    /// `before` is the smallest message id already shown; older messages are
    /// returned in ascending order.
    pub fn messages_page(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<MessagePage, SessionError> {
        let limit = limit.max(1);
        let conn = self.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT id, role, content, status, model_id, device_id,
                    prompt_tokens, completion_tokens, finish_reason, error, created_at
             FROM messages
             WHERE session_id = ?1 AND (?2 IS NULL OR id < ?2)
             ORDER BY id DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![session_id, before, limit as i64], row_to_message)?;
        let mut messages: Vec<StoredMessage> = rows.collect::<Result<_, _>>()?;
        let next_before = (messages.len() == limit).then(|| {
            messages
                .last()
                .expect("non-empty page has a last message")
                .id
        });
        messages.reverse();
        Ok(MessagePage {
            messages,
            next_before,
        })
    }

    /// One page of messages in the requested order (`ascending = false` is
    /// newest first, like the OpenAI Conversations items list).
    ///
    /// `cursor` is the last id of the previous page; `next_before` is the
    /// cursor of the next one.
    pub fn messages_page_ordered(
        &self,
        session_id: &str,
        cursor: Option<i64>,
        limit: usize,
        ascending: bool,
    ) -> Result<MessagePage, SessionError> {
        let limit = limit.max(1);
        let conn = self.lock();
        let (walk, order) = if ascending {
            ("id > ?2", "id ASC")
        } else {
            ("id < ?2", "id DESC")
        };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT id, role, content, status, model_id, device_id,
                    prompt_tokens, completion_tokens, finish_reason, error, created_at
             FROM messages
             WHERE session_id = ?1 AND (?2 IS NULL OR {walk})
             ORDER BY {order}
             LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![session_id, cursor, limit as i64], row_to_message)?;
        let messages: Vec<StoredMessage> = rows.collect::<Result<_, _>>()?;
        let next_before = (messages.len() == limit).then(|| {
            messages
                .last()
                .expect("non-empty page has a last message")
                .id
        });
        Ok(MessagePage {
            messages,
            next_before,
        })
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<bool, SessionError> {
        let changed = self.lock().execute(
            "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, truncate_title(title), self.next_ms()],
        )?;
        Ok(changed > 0)
    }

    /// Delete a session and (via the foreign key) all of its messages.
    pub fn delete(&self, id: &str) -> Result<bool, SessionError> {
        let changed = self
            .lock()
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }
}

fn row_to_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    Ok(SessionSummary {
        id: row.get(0)?,
        title: row.get(1)?,
        model_id: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        message_count: row.get(5)?,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    let status: String = row.get(3)?;
    let prompt_tokens: Option<i64> = row.get(6)?;
    let completion_tokens: Option<i64> = row.get(7)?;
    Ok(StoredMessage {
        id: row.get(0)?,
        role: row.get(1)?,
        content: row.get(2)?,
        status: MessageStatus::from_str(&status),
        model_id: row.get(4)?,
        device_id: row.get(5)?,
        prompt_tokens: prompt_tokens.map(|v| v as u32),
        completion_tokens: completion_tokens.map(|v| v as u32),
        finish_reason: row.get(8)?,
        error: row.get(9)?,
        created_at: row.get(10)?,
    })
}

/// Bring an existing database up to [`SCHEMA_VERSION`].
///
/// Databases created before versioning have `user_version = 0` but already
/// contain the base tables, so every step is idempotent (missing columns are
/// added one by one).
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    for (table, columns) in [("sessions", SESSION_COLUMNS), ("messages", MESSAGE_COLUMNS)] {
        for (name, definition) in columns {
            if !has_column(conn, table, name)? {
                conn.execute(
                    &format!("ALTER TABLE {table} ADD COLUMN {name} {definition}"),
                    [],
                )?;
            }
        }
    }
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fresh 128-bit session id, hex encoded.
pub fn new_session_id() -> String {
    bicycle_protocol::session::new_request_id()
}

/// First `TITLE_MAX_CHARS` characters of a message, as a title.
pub fn truncate_title(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return DEFAULT_TITLE.to_owned();
    }
    let mut title: String = text.chars().take(TITLE_MAX_CHARS).collect();
    if text.chars().count() > TITLE_MAX_CHARS {
        title.push('…');
    }
    title
}

fn now_ms() -> i64 {
    bicycle_protocol::time::now_unix_ms()
}

/// One single-flight lock per session, shared across HTTP handlers.
///
/// A phone has a single KV slot, so two generations of the same conversation
/// must never run at once. Locks live as long as the router process; deleting
/// a session only forgets its placement, not the lock.
#[derive(Debug, Clone, Default)]
pub struct SessionRuntimes {
    inner: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl SessionRuntimes {
    /// Take the session's lock when it is free; `None` means a generation is
    /// already running for that session.
    pub async fn try_lock(&self, session_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let lock = {
            let mut map = self.inner.lock().await;
            map.entry(session_id.to_owned()).or_default().clone()
        };
        lock.try_lock_owned().ok()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("session {0:?} disappeared")]
    Missing(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_append_list_and_delete() {
        let store = SessionStore::open_in_memory().unwrap();
        let first = store.create("model-a", "Hello world").unwrap();
        assert_eq!(first.title, "Hello world");
        assert_eq!(first.message_count, 0);

        assert!(store.append(&first.id, "user", "hi").unwrap());
        assert!(store.append(&first.id, "assistant", "hello").unwrap());
        assert!(!store.append("unknown", "user", "lost").unwrap());

        let messages = store.messages(&first.id).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[1].content, "hello");

        let second = store.create("model-b", "Second").unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, second.id, "most recently updated first");
        assert_eq!(list[1].message_count, 2);

        assert!(store.delete(&first.id).unwrap());
        assert!(
            store.messages(&first.id).unwrap().is_empty(),
            "messages cascade"
        );
        assert!(!store.delete(&first.id).unwrap());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn ensure_keeps_title_and_refreshes_model() {
        let store = SessionStore::open_in_memory().unwrap();
        let session = store.create("model-a", "Keep me").unwrap();
        store.ensure(&session.id, "model-b", "ignored").unwrap();
        let reloaded = store.get(&session.id).unwrap().unwrap();
        assert_eq!(reloaded.title, "Keep me");
        assert_eq!(reloaded.model_id, "model-b");
    }

    #[test]
    fn rename_and_title_truncation() {
        let store = SessionStore::open_in_memory().unwrap();
        let session = store.create("m", "").unwrap();
        assert_eq!(session.title, DEFAULT_TITLE);

        assert!(store.rename(&session.id, "New name").unwrap());
        assert_eq!(store.get(&session.id).unwrap().unwrap().title, "New name");
        assert!(!store.rename("missing", "x").unwrap());

        let long = "a".repeat(TITLE_MAX_CHARS + 10);
        let title = truncate_title(&long);
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS + 1);
        assert!(title.ends_with('…'));
    }

    #[test]
    fn ids_are_unique() {
        assert_ne!(new_session_id(), new_session_id());
        assert_eq!(new_session_id().len(), 32);
    }

    #[test]
    fn message_metadata_and_auto_title() {
        let store = SessionStore::open_in_memory().unwrap();
        let session = store.create("m", DEFAULT_TITLE).unwrap();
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
            .unwrap()
            .unwrap();
        assert!(id > 0);
        assert_eq!(store.get(&session.id).unwrap().unwrap().title, "第一个问题");

        store
            .append_with(
                &session.id,
                "assistant",
                "回答",
                MessageStatus::Partial,
                &meta,
            )
            .unwrap();
        let messages = store.messages(&session.id).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].status, MessageStatus::Partial);
        assert_eq!(messages[1].prompt_tokens, Some(3));
        assert_eq!(messages[1].device_id.as_deref(), Some("phone-1"));

        // Only complete messages are replayed into the next prompt.
        let history = store.history(&session.id, 10).unwrap();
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
                .unwrap(),
            None
        );
    }

    #[test]
    fn session_and_message_pagination() {
        let store = SessionStore::open_in_memory().unwrap();
        for i in 0..5 {
            let session = store.create("m", &format!("s{i}")).unwrap();
            store.append(&session.id, "user", &format!("m{i}")).unwrap();
        }

        let first = store.list_page(2, None, None).unwrap();
        assert_eq!(first.sessions.len(), 2);
        let cursor = first.next_cursor.expect("more pages");
        let second = store.list_page(2, Some(&cursor), None).unwrap();
        assert_eq!(second.sessions.len(), 2);
        assert!(
            second
                .sessions
                .iter()
                .all(|s| !first.sessions.iter().any(|f| f.id == s.id)),
            "pages do not overlap"
        );

        let found = store.list_page(10, None, Some("s3")).unwrap();
        assert_eq!(found.sessions.len(), 1);
        assert_eq!(found.sessions[0].title, "s3");

        let session = store.create("m", "long").unwrap();
        for i in 0..5 {
            store
                .append(&session.id, "user", &format!("msg{i}"))
                .unwrap();
        }
        let page = store.messages_page(&session.id, None, 2).unwrap();
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[1].content, "msg4");
        let older = store
            .messages_page(&session.id, page.next_before, 10)
            .unwrap();
        assert_eq!(older.messages.len(), 3);
        assert_eq!(older.messages[0].content, "msg0");
        assert_eq!(older.next_before, None);
    }

    #[test]
    fn legacy_database_gets_new_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY, model_id TEXT NOT NULL, title TEXT NOT NULL,
                 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
                 role TEXT NOT NULL, content TEXT NOT NULL, token_count INTEGER,
                 created_at INTEGER NOT NULL);
             INSERT INTO sessions VALUES ('s', 'm', 't', 1, 1);
             INSERT INTO messages (session_id, role, content, created_at)
                 VALUES ('s', 'user', 'old', 1);",
        )
        .unwrap();

        let store = SessionStore::from_connection(conn).unwrap();
        let messages = store.messages("s").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "old");
        assert_eq!(messages[0].status, MessageStatus::Complete);
        // The migrated database accepts metadata writes.
        store
            .append_with(
                "s",
                "assistant",
                "new",
                MessageStatus::Error,
                &MessageMeta {
                    error: Some("boom".into()),
                    ..MessageMeta::default()
                },
            )
            .unwrap();
        assert_eq!(
            store.messages("s").unwrap()[1].error.as_deref(),
            Some("boom")
        );
    }

    #[tokio::test]
    async fn session_locks_are_single_flight() {
        let runtimes = SessionRuntimes::default();
        let first = runtimes.try_lock("s1").await.expect("first lock");
        assert!(
            runtimes.try_lock("s1").await.is_none(),
            "one generation per session"
        );
        assert!(
            runtimes.try_lock("s2").await.is_some(),
            "sessions are independent"
        );
        drop(first);
        assert!(
            runtimes.try_lock("s1").await.is_some(),
            "released after the guard drops"
        );
    }
}
