//! Shared SQLite pool setup and embedded migration runners.

use std::{path::Path, str::FromStr, time::Duration};

use sqlx::{
    SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

/// Migrations for `sessions.db` (chat history and tool audit log).
pub(crate) static SESSIONS_MIGRATOR: Migrator = sqlx::migrate!("./migrations/app");
/// Migrations for `kb.db` (knowledge base).
pub(crate) static KB_MIGRATOR: Migrator = sqlx::migrate!("./migrations/kb");

/// File-backed pool with the project's standard pragmas (WAL, foreign keys,
/// normal sync, 5 s busy timeout).
pub(crate) async fn connect_pool(
    path: &Path,
    max_connections: u32,
) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(max_connections)
        .connect_with(options)
        .await
}

/// Ephemeral pool for tests. One connection: every `:memory:` connection is a
/// separate database.
pub(crate) async fn in_memory_pool() -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
}
