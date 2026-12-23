//! Persistent chat history (SQLite).
//!
//! History lives on the PC (docs/architecture.md D6): the phone only keeps a
//! throwaway KV cache. Schema mirrors docs/worker-protocol.md appendix B.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicI64, Ordering},
};

use bicycle_protocol::time::now_unix_ms;
use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::db;

pub const DB_FILE: &str = "sessions.db";
/// Longest stored title, in characters.
pub const TITLE_MAX_CHARS: usize = 60;
/// Title used when the first message is empty.
pub const DEFAULT_TITLE: &str = "新对话";

/// Column list for `SessionSummary` reads, in one place so adding a field
/// cannot drift between the SQL and the row mapper.
const SESSION_SUMMARY_COLS: &str = "s.id, s.title, s.model_id, s.created_at, s.updated_at, \
     (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id) AS message_count, \
     s.agent_id, s.metadata";
/// Column list for `StoredMessage` reads (mapped by name).
const MESSAGE_COLS: &str = "id, role, content, status, model_id, device_id, \
     prompt_tokens, completion_tokens, finish_reason, error, created_at, tool_trace";

/// One conversation, without its messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub model_id: String,
    /// Workspace subdirectory tools and `@` selection use ("" = root).
    pub workspace: String,
    /// Agent profile of this session; `None` means the default profile.
    pub agent_id: Option<String>,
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
}

impl From<String> for MessageStatus {
    fn from(value: String) -> Self {
        match value.as_str() {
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
    /// JSON-encoded array of tool trace steps (`ToolTraceEntry` in `service`).
    pub tool_trace: Option<String>,
}

/// One stored message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct StoredMessage {
    pub id: i64,
    pub role: String,
    pub content: String,
    #[sqlx(try_from = "String")]
    pub status: MessageStatus,
    pub model_id: Option<String>,
    pub device_id: Option<String>,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub finish_reason: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub tool_trace: Option<String>,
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
/// All access goes through the async pool: statements never block a Tokio
/// worker, and concurrent readers do not queue behind a single connection.
#[derive(Debug)]
pub struct SessionStore {
    pool: SqlitePool,
    /// Last timestamp handed out; keeps ordering strict within one millisecond.
    last_ms: AtomicI64,
}

impl SessionStore {
    /// Open (and migrate) the database at `path`.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pool = db::connect_pool(path, 4).await?;
        Self::from_pool(pool).await
    }

    /// Ephemeral store for tests.
    ///
    /// One connection only: each SQLite `:memory:` connection is its own
    /// database, so a pool would see different tables per connection.
    pub async fn open_in_memory() -> Result<Self, SessionError> {
        let pool = db::in_memory_pool().await?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> Result<Self, SessionError> {
        db::SESSIONS_MIGRATOR.run(&pool).await?;
        Ok(Self {
            pool,
            last_ms: AtomicI64::new(now_unix_ms()),
        })
    }

    /// Pool shared with other tables in `sessions.db` (such as the audit log).
    pub fn pool(&self) -> SqlitePool {
        self.pool.clone()
    }

    /// Strictly increasing wall-clock milliseconds, so writes that land in the
    /// same millisecond still sort deterministically (most recent first).
    fn next_ms(&self) -> i64 {
        let now = now_unix_ms();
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
    pub async fn create(
        &self,
        model_id: &str,
        title: &str,
    ) -> Result<SessionSummary, SessionError> {
        let id = new_session_id();
        self.ensure(&id, model_id, title).await?;
        self.get(&id).await?.ok_or(SessionError::Missing(id))
    }

    /// Insert the session if missing; refresh its model and timestamp but
    /// keep the existing title.
    pub async fn ensure(&self, id: &str, model_id: &str, title: &str) -> Result<(), SessionError> {
        let now = self.next_ms();
        sqlx::query(
            "INSERT INTO sessions (id, model_id, title, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
                 model_id = excluded.model_id,
                 updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(model_id)
        .bind(truncate_title(title))
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Result<Option<SessionSummary>, SessionError> {
        let row = sqlx::query_as::<_, SessionSummaryRow>(&format!(
            "SELECT {SESSION_SUMMARY_COLS} FROM sessions s WHERE s.id = ?1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Into::into))
    }

    /// Every session, most recently updated first.
    pub async fn list(&self) -> Result<Vec<SessionSummary>, SessionError> {
        let rows = sqlx::query_as::<_, SessionSummaryRow>(&format!(
            "SELECT {SESSION_SUMMARY_COLS} FROM sessions s ORDER BY s.updated_at DESC, s.id"
        ))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Messages of one session, in insertion order.
    pub async fn messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, SessionError> {
        Ok(sqlx::query_as::<_, StoredMessage>(&format!(
            "SELECT {MESSAGE_COLS} FROM messages WHERE session_id = ?1 ORDER BY id"
        ))
        .bind(session_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The most recent complete messages, oldest first, for prompt replay.
    ///
    /// Partial and failed assistant replies are skipped: they were never fully
    /// seen by the user and would poison the next prompt.
    pub async fn history(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, SessionError> {
        let limit = limit.max(1);
        let mut messages = sqlx::query_as::<_, StoredMessage>(&format!(
            "SELECT {MESSAGE_COLS} FROM messages
             WHERE session_id = ?1 AND status = 'complete'
             ORDER BY id DESC LIMIT ?2"
        ))
        .bind(session_id)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        messages.reverse();
        Ok(messages)
    }

    /// Append a plain message; returns `false` when the session does not exist.
    pub async fn append(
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
            )
            .await?
            .is_some())
    }

    /// Append a message with status and metadata; returns its row id, or
    /// `None` when the session does not exist.
    ///
    /// A session still carrying the default title is titled from its first
    /// user message.
    pub async fn append_with(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        status: MessageStatus,
        meta: &MessageMeta,
    ) -> Result<Option<i64>, SessionError> {
        let now = self.next_ms();
        let mut tx = self.pool.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO messages
                 (session_id, role, content, status, model_id, device_id,
                  prompt_tokens, completion_tokens, finish_reason, error, created_at, tool_trace)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
             WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?1)",
        )
        .bind(session_id)
        .bind(role)
        .bind(content)
        .bind(status.as_str())
        .bind(meta.model_id.as_deref())
        .bind(meta.device_id.as_deref())
        .bind(meta.prompt_tokens.map(i64::from))
        .bind(meta.completion_tokens.map(i64::from))
        .bind(meta.finish_reason.as_deref())
        .bind(meta.error.as_deref())
        .bind(now)
        .bind(meta.tool_trace.as_deref())
        .execute(&mut *tx)
        .await?;
        let rowid = inserted.last_insert_rowid();
        let inserted = inserted.rows_affected();
        let id = (inserted > 0).then_some(rowid);
        if inserted > 0 {
            let title = (role == "user").then(|| truncate_title(content));
            sqlx::query(
                "UPDATE sessions SET
                     updated_at = ?2,
                     title = CASE WHEN title = ?3 AND ?4 IS NOT NULL THEN ?4 ELSE title END
                 WHERE id = ?1",
            )
            .bind(session_id)
            .bind(now)
            .bind(DEFAULT_TITLE)
            .bind(title)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    /// Conversation metadata (JSON object), `None` when the session is gone.
    pub async fn metadata(&self, id: &str) -> Result<Option<serde_json::Value>, SessionError> {
        let text: Option<String> =
            sqlx::query_scalar("SELECT metadata FROM sessions WHERE id = ?1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(text.map(|text| serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}))))
    }

    /// Replace a session's metadata; returns `false` when it does not exist.
    pub async fn set_metadata(
        &self,
        id: &str,
        metadata: &serde_json::Value,
    ) -> Result<bool, SessionError> {
        let text = serde_json::to_string(metadata).unwrap_or_else(|_| "{}".into());
        let changed =
            sqlx::query("UPDATE sessions SET metadata = ?2, updated_at = ?3 WHERE id = ?1")
                .bind(id)
                .bind(text)
                .bind(self.next_ms())
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(changed > 0)
    }

    /// One message of one session.
    pub async fn message(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> Result<Option<StoredMessage>, SessionError> {
        Ok(sqlx::query_as::<_, StoredMessage>(&format!(
            "SELECT {MESSAGE_COLS} FROM messages WHERE session_id = ?1 AND id = ?2"
        ))
        .bind(session_id)
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Delete one message; returns `false` when it is not there.
    pub async fn delete_message(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> Result<bool, SessionError> {
        let changed = sqlx::query("DELETE FROM messages WHERE session_id = ?1 AND id = ?2")
            .bind(session_id)
            .bind(message_id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(changed > 0)
    }

    /// Set the session's workspace subdirectory ("" = the workspace root).
    ///
    /// Stored in the metadata JSON, so no schema migration is needed.
    pub async fn set_workspace(&self, id: &str, workspace: &str) -> Result<bool, SessionError> {
        let Some(mut metadata) = self.metadata(id).await? else {
            return Ok(false);
        };
        if !metadata.is_object() {
            metadata = serde_json::json!({});
        }
        if workspace.is_empty() {
            if let Some(object) = metadata.as_object_mut() {
                object.remove("workspace");
            }
        } else {
            metadata["workspace"] = serde_json::json!(workspace);
        }
        self.set_metadata(id, &metadata).await
    }

    /// External workspace roots authorized from the console, in add order.
    pub async fn list_workspace_roots(&self) -> Result<Vec<PathBuf>, SessionError> {
        let paths: Vec<String> =
            sqlx::query_scalar("SELECT path FROM workspace_roots ORDER BY rowid")
                .fetch_all(&self.pool)
                .await?;
        Ok(paths.into_iter().map(PathBuf::from).collect())
    }

    /// Authorize an external workspace root (idempotent; `path` must be canonical).
    pub async fn add_workspace_root(&self, path: &Path) -> Result<(), SessionError> {
        sqlx::query("INSERT OR IGNORE INTO workspace_roots (path, created_at) VALUES (?1, ?2)")
            .bind(path.to_string_lossy().as_ref())
            .bind(now_unix_ms())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Change the model a session is bound to.
    pub async fn set_model(&self, id: &str, model_id: &str) -> Result<bool, SessionError> {
        let changed =
            sqlx::query("UPDATE sessions SET model_id = ?2, updated_at = ?3 WHERE id = ?1")
                .bind(id)
                .bind(model_id)
                .bind(self.next_ms())
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(changed > 0)
    }

    /// Bind a session to an agent profile (`None` = the default profile).
    pub async fn set_agent(&self, id: &str, agent_id: Option<&str>) -> Result<bool, SessionError> {
        let changed =
            sqlx::query("UPDATE sessions SET agent_id = ?2, updated_at = ?3 WHERE id = ?1")
                .bind(id)
                .bind(agent_id)
                .bind(self.next_ms())
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(changed > 0)
    }

    /// Keyset page of sessions, newest first.
    ///
    /// `cursor` is the id of the last session of the previous page; `query`
    /// filters titles (substring, case-sensitive like SQLite `instr`).
    pub async fn list_page(
        &self,
        limit: usize,
        cursor: Option<&str>,
        query: Option<&str>,
    ) -> Result<SessionPage, SessionError> {
        self.list_page_ordered(limit, cursor, query, false).await
    }

    /// Keyset page of sessions in either direction.
    ///
    /// `ascending` flips both the walk direction and the row order; the
    /// cursor is always the id of the last session of the previous page.
    pub async fn list_page_ordered(
        &self,
        limit: usize,
        cursor: Option<&str>,
        query: Option<&str>,
        ascending: bool,
    ) -> Result<SessionPage, SessionError> {
        let limit = limit.max(1);
        let cursor_key: Option<(i64, String)> = match cursor {
            Some(id) => sqlx::query("SELECT updated_at, id FROM sessions WHERE id = ?1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?
                .map(|row| -> Result<_, sqlx::Error> { Ok((row.try_get(0)?, row.try_get(1)?)) })
                .transpose()?,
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
        let rows = sqlx::query_as::<_, SessionSummaryRow>(&format!(
            "SELECT {SESSION_SUMMARY_COLS}
             FROM sessions s
             WHERE (?1 = '' OR instr(s.title, ?1) > 0)
               AND (?2 IS NULL OR {walk})
             ORDER BY {order}
             LIMIT ?4"
        ))
        .bind(query.unwrap_or(""))
        .bind(cursor_updated)
        .bind(cursor_id)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        let sessions: Vec<SessionSummary> = rows.into_iter().map(Into::into).collect();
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
    pub async fn messages_page(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<MessagePage, SessionError> {
        let limit = limit.max(1);
        let mut messages = sqlx::query_as::<_, StoredMessage>(&format!(
            "SELECT {MESSAGE_COLS} FROM messages
             WHERE session_id = ?1 AND (?2 IS NULL OR id < ?2)
             ORDER BY id DESC LIMIT ?3"
        ))
        .bind(session_id)
        .bind(before)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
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
    pub async fn messages_page_ordered(
        &self,
        session_id: &str,
        cursor: Option<i64>,
        limit: usize,
        ascending: bool,
    ) -> Result<MessagePage, SessionError> {
        let limit = limit.max(1);
        let (walk, order) = if ascending {
            ("id > ?2", "id ASC")
        } else {
            ("id < ?2", "id DESC")
        };
        let messages = sqlx::query_as::<_, StoredMessage>(&format!(
            "SELECT {MESSAGE_COLS} FROM messages
             WHERE session_id = ?1 AND (?2 IS NULL OR {walk})
             ORDER BY {order} LIMIT ?3"
        ))
        .bind(session_id)
        .bind(cursor)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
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

    pub async fn rename(&self, id: &str, title: &str) -> Result<bool, SessionError> {
        let changed = sqlx::query("UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1")
            .bind(id)
            .bind(truncate_title(title))
            .bind(self.next_ms())
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(changed > 0)
    }

    /// Delete a session and (via the foreign key) all of its messages.
    pub async fn delete(&self, id: &str) -> Result<bool, SessionError> {
        let changed = sqlx::query("DELETE FROM sessions WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(changed > 0)
    }
}

/// DB projection behind [`SessionSummary`]: `workspace` is unpacked from the
/// JSON `metadata` column after decoding.
#[derive(sqlx::FromRow)]
struct SessionSummaryRow {
    id: String,
    title: String,
    model_id: String,
    created_at: i64,
    updated_at: i64,
    message_count: i64,
    agent_id: Option<String>,
    metadata: String,
}

impl From<SessionSummaryRow> for SessionSummary {
    fn from(row: SessionSummaryRow) -> Self {
        let workspace = serde_json::from_str::<serde_json::Value>(&row.metadata)
            .ok()
            .and_then(|value| value.get("workspace")?.as_str().map(str::to_owned))
            .unwrap_or_default();
        Self {
            id: row.id,
            title: row.title,
            model_id: row.model_id,
            workspace,
            agent_id: row.agent_id,
            created_at: row.created_at,
            updated_at: row.updated_at,
            message_count: row.message_count,
        }
    }
}

/// Fresh UUID v4 session id.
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

/// One cached Responses API object (local `store: true` or bridged upstream).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StoredResponse {
    pub id: String,
    pub model: String,
    pub status: String,
    pub body: serde_json::Value,
    pub input_items: serde_json::Value,
    /// Flattened prior chat messages (`ChatMessage` JSON) for `previous_response_id`.
    pub context_messages: serde_json::Value,
    /// Upstream provider name when cached from an OpenAI upstream (`""` = local).
    pub provider: String,
    pub upstream_id: String,
}

const STORED_RESPONSE_COLS: &str =
    "id, model, status, body, input_items, context_messages,      provider, upstream_id";

#[derive(sqlx::FromRow)]
struct StoredResponseRow {
    id: String,
    model: String,
    status: String,
    body: String,
    input_items: String,
    context_messages: String,
    provider: String,
    upstream_id: String,
}

impl From<StoredResponseRow> for StoredResponse {
    fn from(row: StoredResponseRow) -> Self {
        Self {
            id: row.id,
            model: row.model,
            status: row.status,
            body: serde_json::from_str(&row.body).unwrap_or(serde_json::Value::Null),
            input_items: serde_json::from_str(&row.input_items)
                .unwrap_or_else(|_| serde_json::json!([])),
            context_messages: serde_json::from_str(&row.context_messages)
                .unwrap_or_else(|_| serde_json::json!([])),
            provider: row.provider,
            upstream_id: row.upstream_id,
        }
    }
}

impl SessionStore {
    /// Insert or replace a cached response; caps the cache at 10,000 newest rows.
    pub async fn put_stored_response(&self, record: &StoredResponse) -> Result<(), SessionError> {
        let body = serde_json::to_string(&record.body).unwrap_or_else(|_| "null".to_owned());
        let input_items =
            serde_json::to_string(&record.input_items).unwrap_or_else(|_| "[]".to_owned());
        let context_messages =
            serde_json::to_string(&record.context_messages).unwrap_or_else(|_| "[]".to_owned());
        sqlx::query(
            "INSERT INTO stored_responses (id, model, status, body, input_items, context_messages, provider, upstream_id, created_at)              VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)              ON CONFLICT(id) DO UPDATE SET model = excluded.model, status = excluded.status, body = excluded.body,              input_items = excluded.input_items, context_messages = excluded.context_messages,              provider = excluded.provider, upstream_id = excluded.upstream_id, created_at = excluded.created_at",
        )
        .bind(&record.id)
        .bind(&record.model)
        .bind(&record.status)
        .bind(body)
        .bind(input_items)
        .bind(context_messages)
        .bind(&record.provider)
        .bind(&record.upstream_id)
        .bind(self.next_ms())
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "DELETE FROM stored_responses WHERE id IN (              SELECT id FROM stored_responses ORDER BY created_at DESC LIMIT -1 OFFSET 10000)",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_stored_response(
        &self,
        id: &str,
    ) -> Result<Option<StoredResponse>, SessionError> {
        let row = sqlx::query_as::<_, StoredResponseRow>(&format!(
            "SELECT {STORED_RESPONSE_COLS} FROM stored_responses WHERE id = ?1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Into::into))
    }

    /// Delete a cached response; returns false when the id was unknown.
    pub async fn delete_stored_response(&self, id: &str) -> Result<bool, SessionError> {
        let result = sqlx::query("DELETE FROM stored_responses WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] sqlx::Error),
    #[error("sqlite migration: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("session {0:?} disappeared")]
    Missing(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stored_responses_upsert_get_and_delete() {
        let store = SessionStore::open_in_memory().await.unwrap();
        assert!(store.get_stored_response("r1").await.unwrap().is_none());
        let mut rec = StoredResponse {
            id: "r1".into(),
            model: "m".into(),
            status: "completed".into(),
            body: serde_json::json!({ "id": "r1", "status": "completed" }),
            input_items: serde_json::json!([{ "role": "user", "content": "hi" }]),
            context_messages: serde_json::json!([]),
            provider: String::new(),
            upstream_id: String::new(),
        };
        store.put_stored_response(&rec).await.unwrap();
        rec.status = "in_progress".into();
        store.put_stored_response(&rec).await.unwrap();
        let got = store.get_stored_response("r1").await.unwrap().unwrap();
        assert_eq!(got.status, "in_progress");
        assert_eq!(got.input_items[0]["role"], "user");
        assert!(store.delete_stored_response("r1").await.unwrap());
        assert!(!store.delete_stored_response("r1").await.unwrap());
    }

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
    async fn agent_binding_is_stored_and_cleared() {
        let store = SessionStore::open_in_memory().await.unwrap();
        let session = store.create("m", "对话").await.unwrap();
        assert_eq!(session.agent_id, None, "no profile means the default one");

        assert!(store.set_agent(&session.id, Some("tools")).await.unwrap());
        assert_eq!(
            store.get(&session.id).await.unwrap().unwrap().agent_id,
            Some("tools".into())
        );
        assert_eq!(
            store.list().await.unwrap()[0].agent_id,
            Some("tools".into())
        );

        assert!(store.set_agent(&session.id, None).await.unwrap());
        assert_eq!(
            store.get(&session.id).await.unwrap().unwrap().agent_id,
            None
        );
        assert!(!store.set_agent("missing", Some("tools")).await.unwrap());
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
            tool_trace: None,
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
}
