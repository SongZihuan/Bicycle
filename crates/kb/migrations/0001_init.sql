CREATE TABLE kb_collections (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    embedding_model TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE TABLE kb_documents (
    id            TEXT PRIMARY KEY,
    collection_id TEXT NOT NULL REFERENCES kb_collections(id) ON DELETE CASCADE,
    name          TEXT NOT NULL,
    created_at    INTEGER NOT NULL
);

CREATE TABLE kb_chunks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    document_id   TEXT NOT NULL REFERENCES kb_documents(id) ON DELETE CASCADE,
    collection_id TEXT NOT NULL,
    chunk_index   INTEGER NOT NULL,
    text          TEXT NOT NULL,
    dims          INTEGER NOT NULL,
    embedding     BLOB NOT NULL
);

CREATE INDEX kb_documents_by_collection ON kb_documents(collection_id);
CREATE INDEX kb_chunks_by_collection ON kb_chunks(collection_id);
