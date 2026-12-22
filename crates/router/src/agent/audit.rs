//! Durable tool-execution audit trail.
//!
//! Every router-side tool call (`read_file`, `kb_search`, MCP tools) is
//! appended to SQLite with its arguments, outcome, duration and session, and
//! exposed through `GET /control/audit`. Writes never fail a tool call: a
//! broken audit database only logs a warning.

use serde::Serialize;
use sqlx::SqlitePool;

use crate::db;
/// Longest stored outcome, in characters.
pub const MAX_OUTCOME_CHARS: usize = 2000;
const PAGE_MAX: u32 = 500;

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("audit database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("audit migration: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
}

/// New execution to append to the log.
#[derive(Debug, Clone, Copy)]
pub struct NewAuditEntry<'a> {
    pub tool: &'a str,
    pub arguments: &'a str,
    pub ok: bool,
    pub outcome: &'a str,
    pub elapsed_ms: i64,
    pub session_id: Option<&'a str>,
}

/// One recorded tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct AuditEntry {
    pub id: i64,
    pub tool: String,
    pub arguments: String,
    pub ok: bool,
    pub outcome: String,
    pub elapsed_ms: i64,
    pub session_id: Option<String>,
    pub created_at: i64,
}

/// SQLite-backed audit log. Lives in `sessions.db` on a shared pool; its table
/// is created by the app migrations (`migrations/app/0002_audit.sql`).
#[derive(Debug)]
pub struct AuditLog {
    pool: SqlitePool,
}

impl AuditLog {
    /// Wrap an already-migrated pool belonging to `sessions.db`.
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Ephemeral log for tests on an isolated in-memory `sessions.db` schema.
    pub async fn open_in_memory() -> Result<Self, AuditError> {
        let pool = db::in_memory_pool().await?;
        db::SESSIONS_MIGRATOR.run(&pool).await?;
        Ok(Self { pool })
    }

    /// Append one execution; returns its row id.
    pub async fn record(&self, entry: &NewAuditEntry<'_>) -> Result<i64, AuditError> {
        let inserted = sqlx::query(
            "INSERT INTO tool_audit
                 (tool, arguments, ok, outcome, elapsed_ms, session_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(entry.tool)
        .bind(truncate(entry.arguments, MAX_OUTCOME_CHARS))
        .bind(entry.ok as i64)
        .bind(truncate(entry.outcome, MAX_OUTCOME_CHARS))
        .bind(entry.elapsed_ms)
        .bind(entry.session_id)
        .bind(bicycle_protocol::time::now_unix_ms())
        .execute(&self.pool)
        .await?;
        Ok(inserted.last_insert_rowid())
    }

    /// Newest entries first.
    pub async fn list(&self, limit: u32, offset: u32) -> Result<Vec<AuditEntry>, AuditError> {
        Ok(sqlx::query_as::<_, AuditEntry>(
            "SELECT id, tool, arguments, ok, outcome, elapsed_ms, session_id, created_at
             FROM tool_audit ORDER BY created_at DESC, id DESC LIMIT ?1 OFFSET ?2",
        )
        .bind(limit.clamp(1, PAGE_MAX) as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await?)
    }
}

fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((byte_end, _)) => {
            let mut out = String::with_capacity(byte_end + '…'.len_utf8());
            out.push_str(&text[..byte_end]);
            out.push('…');
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry<'a>(
        tool: &'a str,
        arguments: &'a str,
        ok: bool,
        outcome: &'a str,
        session_id: Option<&'a str>,
    ) -> NewAuditEntry<'a> {
        NewAuditEntry {
            tool,
            arguments,
            ok,
            outcome,
            elapsed_ms: 12,
            session_id,
        }
    }

    #[tokio::test]
    async fn entries_are_recorded_newest_first_and_truncated() {
        let log = AuditLog::open_in_memory().await.unwrap();
        let long = "字".repeat(MAX_OUTCOME_CHARS + 10);
        log.record(&entry(
            "read_file",
            r#"{"path":"a"}"#,
            true,
            "内容",
            Some("s1"),
        ))
        .await
        .unwrap();
        log.record(&entry("kb_search", &long, false, &long, None))
            .await
            .unwrap();

        let entries = log.list(10, 0).await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].tool, "kb_search");
        assert!(!entries[0].ok);
        assert_eq!(entries[0].outcome.chars().count(), MAX_OUTCOME_CHARS + 1);
        assert_eq!(
            entries[0].arguments.chars().count(),
            MAX_OUTCOME_CHARS + 1,
            "arguments are capped too"
        );
        assert_eq!(entries[1].tool, "read_file");
        assert!(entries[1].ok);
        assert_eq!(entries[1].session_id.as_deref(), Some("s1"));

        assert_eq!(log.list(1, 1).await.unwrap()[0].tool, "read_file");
        assert_eq!(
            log.list(0, 0).await.unwrap().len(),
            1,
            "limit clamps to at least 1"
        );
    }

    #[tokio::test]
    async fn audit_shares_sessions_database_pool() {
        let store = crate::conversations::store::SessionStore::open_in_memory()
            .await
            .unwrap();
        let log = AuditLog::from_pool(store.pool());
        log.record(&entry("read_file", "{}", true, "ok", Some("s1")))
            .await
            .unwrap();
        let session = store.create("m", "t").await.unwrap();
        assert_eq!(session.title, "t");
        assert_eq!(log.list(10, 0).await.unwrap().len(), 1);
    }
}
