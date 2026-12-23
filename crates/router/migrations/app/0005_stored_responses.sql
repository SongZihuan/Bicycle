-- Responses API objects cached locally (`store: true` or bridged upstreams)
-- plus the upstream provider hint used to route GET/DELETE /v1/responses/{id}.
CREATE TABLE IF NOT EXISTS stored_responses (
    id               TEXT PRIMARY KEY,
    model            TEXT NOT NULL,
    status           TEXT NOT NULL,
    body             TEXT NOT NULL,
    input_items      TEXT NOT NULL DEFAULT '[]',
    context_messages TEXT NOT NULL DEFAULT '[]',
    provider         TEXT NOT NULL DEFAULT '',
    upstream_id      TEXT NOT NULL DEFAULT '',
    created_at       INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_stored_responses_created
    ON stored_responses(created_at);
