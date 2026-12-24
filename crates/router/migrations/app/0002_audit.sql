CREATE TABLE tool_audit (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    tool        TEXT NOT NULL,
    arguments   TEXT NOT NULL,
    ok          INTEGER NOT NULL,
    outcome     TEXT NOT NULL,
    elapsed_ms  INTEGER NOT NULL,
    session_id  TEXT,
    created_at  INTEGER NOT NULL
);

CREATE INDEX tool_audit_by_time ON tool_audit(created_at DESC, id DESC);
