//! Durable tool-execution audit trail.
//!
//! Every router-side tool call (`read_file`, `kb_search`, MCP tools) is
//! appended to SQLite with its arguments, outcome, duration and session, and
//! exposed through `GET /control/audit`. Writes never fail a tool call: a
//! broken audit database only logs a warning.

use std::{path::Path, str::FromStr, time::Duration};

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sqlx::{
    Row, SqlitePool,
    sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
    },
};

use crate::{control_api::authorize, http::AppState};

pub const DB_FILE: &str = "audit.db";
/// Longest stored outcome, in characters.
pub const MAX_OUTCOME_CHARS: usize = 2000;
const PAGE_MAX: u32 = 500;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS tool_audit (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    tool        TEXT NOT NULL,
    arguments   TEXT NOT NULL,
    ok          INTEGER NOT NULL,
    outcome     TEXT NOT NULL,
    elapsed_ms  INTEGER NOT NULL,
    session_id  TEXT,
    created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS tool_audit_by_time ON tool_audit(created_at DESC, id DESC);
"#;

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("audit database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("audit files: {0}")]
    Io(#[from] std::io::Error),
}

/// One recorded tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

/// SQLite-backed audit log.
#[derive(Debug)]
pub struct AuditLog {
    pool: SqlitePool,
}

impl AuditLog {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, AuditError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    /// Ephemeral log for tests (one connection: `:memory:` is per connection).
    pub async fn open_in_memory() -> Result<Self, AuditError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> Result<Self, AuditError> {
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        Ok(Self { pool })
    }

    /// Append one execution; returns its row id.
    #[allow(clippy::too_many_arguments)]
    pub async fn record(
        &self,
        tool: &str,
        arguments: &str,
        ok: bool,
        outcome: &str,
        elapsed_ms: i64,
        session_id: Option<&str>,
    ) -> Result<i64, AuditError> {
        let inserted = sqlx::query(
            "INSERT INTO tool_audit
                 (tool, arguments, ok, outcome, elapsed_ms, session_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(tool)
        .bind(truncate(arguments, MAX_OUTCOME_CHARS))
        .bind(ok as i64)
        .bind(truncate(outcome, MAX_OUTCOME_CHARS))
        .bind(elapsed_ms)
        .bind(session_id)
        .bind(bicycle_protocol::time::now_unix_ms())
        .execute(&self.pool)
        .await?;
        Ok(inserted.last_insert_rowid())
    }

    /// Newest entries first.
    pub async fn list(&self, limit: u32, offset: u32) -> Result<Vec<AuditEntry>, AuditError> {
        let rows = sqlx::query(
            "SELECT id, tool, arguments, ok, outcome, elapsed_ms, session_id, created_at
             FROM tool_audit ORDER BY created_at DESC, id DESC LIMIT ?1 OFFSET ?2",
        )
        .bind(limit.clamp(1, PAGE_MAX) as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_entry).collect())
    }
}

fn row_to_entry(row: &SqliteRow) -> AuditEntry {
    AuditEntry {
        id: row.get("id"),
        tool: row.get("tool"),
        arguments: row.get("arguments"),
        ok: row.get::<i64, _>("ok") != 0,
        outcome: row.get("outcome"),
        elapsed_ms: row.get("elapsed_ms"),
        session_id: row.get("session_id"),
        created_at: row.get("created_at"),
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Query parameters of `GET /control/audit`.
#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

/// `GET /control/audit`: newest tool executions first.
pub async fn list_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Vec<AuditEntry>>, Response> {
    authorize(&state, &headers)?;
    let limit = query.limit.unwrap_or(50);
    let offset = query.offset.unwrap_or(0);
    state
        .audit
        .list(limit, offset)
        .await
        .map(Json)
        .map_err(|err| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
