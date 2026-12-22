-- External workspace directories authorized from the console (`+` picker).
-- Kept alongside `[agent] workspace_roots` from config.toml; both are honored.
CREATE TABLE workspace_roots (
    path       TEXT PRIMARY KEY,
    created_at INTEGER NOT NULL
);
