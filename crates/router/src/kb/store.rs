//! Knowledge base for the private RAG assistant.
//!
//! Documents are chunked, embedded on a worker (through the same embedding
//! path as `POST /v1/embeddings`) and stored in SQLite next to their vectors.
//! Retrieval is a brute-force cosine scan per collection: correct and fast
//! enough for the LAN-scale corpora this product targets (an `sqlite-vec`
//! index can replace the scan without changing the API).
//!
//! Design notes:
//!
//! - Embeddings are L2-normalized at write time, so cosine similarity is a
//!   plain dot product at query time.
//! - Chunking is character based (not byte or token based) so CJK documents
//!   split at a predictable size.
//! - The store never talks to a worker: callers embed texts and hand the
//!   vectors in, which keeps ingestion testable without a model.

use std::{
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use sqlx::{
    Row, SqlitePool,
    sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
    },
};

pub const DB_FILE: &str = "kb.db";
/// Characters per chunk when a document is ingested.
pub const DEFAULT_CHUNK_CHARS: usize = 800;
/// Characters repeated between hard-split chunks of one long paragraph.
pub const DEFAULT_CHUNK_OVERLAP: usize = 120;
/// Most chunks a single query may retrieve.
pub const MAX_TOP_K: usize = 12;
/// Chunks retrieved per query when the caller does not choose.
pub const DEFAULT_TOP_K: usize = 4;
/// Weight of the vector score in hybrid retrieval.
const VECTOR_WEIGHT: f32 = 0.7;
/// Weight of the BM25 keyword score in hybrid retrieval.
const KEYWORD_WEIGHT: f32 = 0.3;
/// Rerank bonus when a chunk contains the query verbatim.
const EXACT_PHRASE_BONUS: f32 = 0.05;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS kb_collections (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    embedding_model TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS kb_documents (
    id            TEXT PRIMARY KEY,
    collection_id TEXT NOT NULL REFERENCES kb_collections(id) ON DELETE CASCADE,
    name          TEXT NOT NULL,
    created_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS kb_chunks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    document_id   TEXT NOT NULL REFERENCES kb_documents(id) ON DELETE CASCADE,
    collection_id TEXT NOT NULL,
    chunk_index   INTEGER NOT NULL,
    text          TEXT NOT NULL,
    dims          INTEGER NOT NULL,
    embedding     BLOB NOT NULL
);

CREATE INDEX IF NOT EXISTS kb_documents_by_collection ON kb_documents(collection_id);
CREATE INDEX IF NOT EXISTS kb_chunks_by_collection ON kb_chunks(collection_id);
"#;

/// Why a knowledge base operation failed.
#[derive(Debug, thiserror::Error)]
pub enum KbError {
    #[error("knowledge base database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("knowledge base files: {0}")]
    Io(#[from] std::io::Error),
    #[error("collection {0:?} not found")]
    CollectionNotFound(String),
    #[error("document {0:?} not found")]
    DocumentNotFound(String),
    #[error("embedding dimension mismatch: expected {expected}, got {got}")]
    DimensionMismatch { expected: usize, got: usize },
}

type KbResult<T> = Result<T, KbError>;

/// One document collection, with its current size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KbCollection {
    pub id: String,
    pub name: String,
    /// Model used to embed documents and queries of this collection.
    pub embedding_model: String,
    pub created_at: i64,
    pub document_count: i64,
    pub chunk_count: i64,
}

/// One ingested document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KbDocument {
    pub id: String,
    pub collection_id: String,
    pub name: String,
    pub chunk_count: i64,
    pub created_at: i64,
}

/// One stored chunk of a document, without its vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KbChunk {
    pub id: i64,
    pub document_id: String,
    pub chunk_index: i64,
    pub text: String,
    pub dims: i64,
}

/// One retrieved chunk, with its similarity to the query.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KbChunkHit {
    pub chunk_id: i64,
    pub document_id: String,
    pub document_name: String,
    pub chunk_index: i64,
    pub text: String,
    pub score: f32,
}

/// SQLite-backed knowledge base.
#[derive(Debug)]
pub struct KbStore {
    pool: SqlitePool,
    /// Last timestamp handed out; keeps ordering strict within one millisecond.
    last_ms: AtomicI64,
}

impl KbStore {
    /// Open (and migrate) the database at `path`.
    pub async fn open(path: impl AsRef<std::path::Path>) -> KbResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    /// Ephemeral store for tests. One connection: every `:memory:` connection
    /// is a separate database.
    pub async fn open_in_memory() -> KbResult<Self> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> KbResult<Self> {
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        Ok(Self {
            pool,
            last_ms: AtomicI64::new(now_ms()),
        })
    }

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

    /// Create a collection; ids are generated here.
    pub async fn create_collection(
        &self,
        name: &str,
        embedding_model: &str,
    ) -> KbResult<KbCollection> {
        let id = new_id("kb");
        let now = self.next_ms();
        sqlx::query(
            "INSERT INTO kb_collections (id, name, embedding_model, created_at)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&id)
        .bind(name)
        .bind(embedding_model)
        .bind(now)
        .execute(&self.pool)
        .await?;
        self.get_collection(&id)
            .await?
            .ok_or(KbError::CollectionNotFound(id))
    }

    pub async fn get_collection(&self, id: &str) -> KbResult<Option<KbCollection>> {
        let row = sqlx::query(
            "SELECT c.id, c.name, c.embedding_model, c.created_at,
                    (SELECT COUNT(*) FROM kb_documents d WHERE d.collection_id = c.id),
                    (SELECT COUNT(*) FROM kb_chunks k WHERE k.collection_id = c.id)
             FROM kb_collections c WHERE c.id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(row_to_collection))
    }

    pub async fn list_collections(&self) -> KbResult<Vec<KbCollection>> {
        let rows = sqlx::query(
            "SELECT c.id, c.name, c.embedding_model, c.created_at,
                    (SELECT COUNT(*) FROM kb_documents d WHERE d.collection_id = c.id),
                    (SELECT COUNT(*) FROM kb_chunks k WHERE k.collection_id = c.id)
             FROM kb_collections c ORDER BY c.created_at DESC, c.id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_collection).collect())
    }

    /// Delete a collection and everything under it.
    pub async fn delete_collection(&self, id: &str) -> KbResult<bool> {
        let deleted = sqlx::query("DELETE FROM kb_collections WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(deleted.rows_affected() > 0)
    }

    /// Store one document's chunks (text plus already-normalized vectors).
    ///
    /// All vectors must share the same dimension; the first one defines it.
    pub async fn add_document(
        &self,
        collection_id: &str,
        name: &str,
        chunks: &[(String, Vec<f32>)],
    ) -> KbResult<KbDocument> {
        if self.get_collection(collection_id).await?.is_none() {
            return Err(KbError::CollectionNotFound(collection_id.to_owned()));
        }
        let id = new_id("doc");
        let now = self.next_ms();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO kb_documents (id, collection_id, name, created_at)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&id)
        .bind(collection_id)
        .bind(name)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        let mut dims: Option<usize> = None;
        for (index, (text, vector)) in chunks.iter().enumerate() {
            match dims {
                None => dims = Some(vector.len()),
                Some(expected) if expected != vector.len() => {
                    return Err(KbError::DimensionMismatch {
                        expected,
                        got: vector.len(),
                    });
                }
                Some(_) => {}
            }
            sqlx::query(
                "INSERT INTO kb_chunks
                     (document_id, collection_id, chunk_index, text, dims, embedding)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(&id)
            .bind(collection_id)
            .bind(index as i64)
            .bind(text)
            .bind(vector.len() as i64)
            .bind(vector_to_blob(vector))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(KbDocument {
            id,
            collection_id: collection_id.to_owned(),
            name: name.to_owned(),
            chunk_count: chunks.len() as i64,
            created_at: now,
        })
    }

    pub async fn list_documents(&self, collection_id: &str) -> KbResult<Vec<KbDocument>> {
        let rows = sqlx::query(
            "SELECT d.id, d.collection_id, d.name, d.created_at,
                    (SELECT COUNT(*) FROM kb_chunks k WHERE k.document_id = d.id)
             FROM kb_documents d
             WHERE d.collection_id = ?1
             ORDER BY d.created_at DESC, d.id",
        )
        .bind(collection_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_document).collect())
    }

    pub async fn delete_document(&self, id: &str) -> KbResult<bool> {
        let deleted = sqlx::query("DELETE FROM kb_documents WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(deleted.rows_affected() > 0)
    }

    /// Chunks of one document in ingestion order, for the console's viewer.
    pub async fn list_chunks(
        &self,
        document_id: &str,
        limit: u32,
        offset: u32,
    ) -> KbResult<Vec<KbChunk>> {
        let rows = sqlx::query(
            "SELECT id, document_id, chunk_index, text, dims
             FROM kb_chunks WHERE document_id = ?1
             ORDER BY chunk_index LIMIT ?2 OFFSET ?3",
        )
        .bind(document_id)
        .bind(limit.clamp(1, 500) as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| KbChunk {
                id: row.get("id"),
                document_id: row.get("document_id"),
                chunk_index: row.get("chunk_index"),
                text: row.get("text"),
                dims: row.get("dims"),
            })
            .collect())
    }

    /// Top-`top_k` chunks of a collection by a hybrid score: cosine
    /// similarity fused with BM25 over the chunk text.
    ///
    /// The query vector is normalized here; stored vectors already are. A
    /// dimension mismatch with the stored vectors skips that chunk (a
    /// collection whose embedding model changed must be re-ingested).
    pub async fn search(
        &self,
        collection_id: &str,
        query_text: &str,
        query: &[f32],
        top_k: usize,
    ) -> KbResult<Vec<KbChunkHit>> {
        let mut query_vector = query.to_vec();
        normalize(&mut query_vector);
        let rows = sqlx::query(
            "SELECT k.id, k.document_id, d.name, k.chunk_index, k.text, k.embedding
             FROM kb_chunks k JOIN kb_documents d ON d.id = k.document_id
             WHERE k.collection_id = ?1",
        )
        .bind(collection_id)
        .fetch_all(&self.pool)
        .await?;

        let mut candidates: Vec<(KbChunkHit, String)> = Vec::new();
        for row in &rows {
            let blob: Vec<u8> = row.get("embedding");
            let vector = blob_to_vector(&blob);
            if vector.len() != query_vector.len() {
                continue;
            }
            let text: String = row.get("text");
            candidates.push((
                KbChunkHit {
                    chunk_id: row.get("id"),
                    document_id: row.get("document_id"),
                    document_name: row.get("name"),
                    chunk_index: row.get("chunk_index"),
                    text: text.clone(),
                    score: dot(&query_vector, &vector),
                },
                text,
            ));
        }

        // Fuse both rankings, each min-max normalized over the candidates.
        let terms = tokenize(query_text);
        let keyword_scores = bm25(
            &terms,
            &candidates
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
        );
        let vector_scores: Vec<f32> = candidates.iter().map(|(hit, _)| hit.score).collect();
        let (vector_min, vector_max) = min_max(&vector_scores);
        let (keyword_min, keyword_max) = min_max(&keyword_scores);

        let mut hits: Vec<KbChunkHit> = candidates
            .into_iter()
            .zip(keyword_scores)
            .map(|((mut hit, text), keyword)| {
                let vector = scale01(hit.score, vector_min, vector_max);
                let keyword = scale01(keyword, keyword_min, keyword_max);
                hit.score = VECTOR_WEIGHT * vector + KEYWORD_WEIGHT * keyword;
                // Rerank: an exact phrase match is strong evidence.
                if !query_text.trim().is_empty() && text.contains(query_text.trim()) {
                    hit.score += EXACT_PHRASE_BONUS;
                }
                hit
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.chunk_id.cmp(&b.chunk_id))
        });
        hits.truncate(top_k.clamp(1, MAX_TOP_K));
        Ok(hits)
    }
}

fn row_to_collection(row: &SqliteRow) -> KbCollection {
    KbCollection {
        id: row.get("id"),
        name: row.get("name"),
        embedding_model: row.get("embedding_model"),
        created_at: row.get("created_at"),
        document_count: row.get(4),
        chunk_count: row.get(5),
    }
}

fn row_to_document(row: &SqliteRow) -> KbDocument {
    KbDocument {
        id: row.get("id"),
        collection_id: row.get("collection_id"),
        name: row.get("name"),
        chunk_count: row.get(4),
        created_at: row.get("created_at"),
    }
}

/// Fresh prefixed id, e.g. `kb_1a2b…`.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", bicycle_protocol::session::new_request_id())
}

// ============================================================================
// Chunking and vector math
// ============================================================================

/// Split `text` into chunks of at most `max_chars` characters.
///
/// Paragraphs are kept whole while they fit; a paragraph longer than
/// `max_chars` is hard-split into overlapping windows. Whitespace-only input
/// yields no chunks.
pub fn chunk_text(text: &str, max_chars: usize, overlap: usize) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars.max(64);
    let overlap = overlap.min(max_chars / 2);

    let mut chunks = Vec::new();
    let mut current = String::new();
    for paragraph in text.split("\n\n") {
        let paragraph = paragraph.trim();
        if paragraph.is_empty() {
            continue;
        }
        if paragraph.chars().count() > max_chars {
            if !current.trim().is_empty() {
                chunks.push(current.trim().to_owned());
                current.clear();
            }
            chunks.extend(hard_split(paragraph, max_chars, overlap));
            continue;
        }
        let used = if current.is_empty() {
            0
        } else {
            current.chars().count() + 1
        };
        if used + paragraph.chars().count() > max_chars && !current.is_empty() {
            chunks.push(current.trim().to_owned());
            current.clear();
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(paragraph);
    }
    if !current.trim().is_empty() {
        chunks.push(current.trim().to_owned());
    }
    chunks
}

/// Fixed-size windows with `overlap` characters repeated between neighbours.
fn hard_split(text: &str, max_chars: usize, overlap: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let step = max_chars.saturating_sub(overlap).max(1);
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + max_chars).min(chars.len());
        pieces.push(chars[start..end].iter().collect());
        if end == chars.len() {
            break;
        }
        start += step;
    }
    pieces
}

/// Scale `vector` to unit length in place (no-op for the zero vector).
pub fn normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for value in vector.iter_mut() {
            *value /= norm;
        }
    }
}

/// Dot product; cosine similarity for unit vectors.
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Lowercase ASCII words plus CJK characters and character bigrams.
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            word.push(ch.to_ascii_lowercase());
        } else {
            if !word.is_empty() {
                tokens.push(std::mem::take(&mut word));
            }
            if is_cjk(ch) {
                tokens.push(ch.to_string());
            }
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    let chars: Vec<char> = text.chars().collect();
    for pair in chars.windows(2) {
        if is_cjk(pair[0]) && is_cjk(pair[1]) {
            tokens.push(format!("{}{}", pair[0], pair[1]));
        }
    }
    tokens
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Okapi BM25 of each document against the query terms.
fn bm25(query: &[String], documents: &[&str]) -> Vec<f32> {
    const K1: f32 = 1.2;
    const B: f32 = 0.75;
    let tokenized: Vec<Vec<String>> = documents.iter().map(|doc| tokenize(doc)).collect();
    let count = tokenized.len() as f32;
    if count == 0.0 {
        return Vec::new();
    }
    let average_len = tokenized.iter().map(Vec::len).sum::<usize>() as f32 / count;
    let mut scores = vec![0.0f32; tokenized.len()];
    for term in query {
        let document_frequency = tokenized.iter().filter(|doc| doc.contains(term)).count() as f32;
        if document_frequency == 0.0 {
            continue;
        }
        let idf = ((count - document_frequency + 0.5) / (document_frequency + 0.5) + 1.0).ln();
        for (index, doc) in tokenized.iter().enumerate() {
            let frequency = doc.iter().filter(|token| *token == term).count() as f32;
            if frequency == 0.0 {
                continue;
            }
            let length = doc.len() as f32;
            scores[index] += idf * frequency * (K1 + 1.0)
                / (frequency + K1 * (1.0 - B + B * length / average_len.max(1.0)));
        }
    }
    scores
}

fn min_max(values: &[f32]) -> (f32, f32) {
    values
        .iter()
        .copied()
        .fold((f32::MAX, f32::MIN), |(min, max), value| {
            (min.min(value), max.max(value))
        })
}

/// Min-max to [0, 1]; a flat list scores 0 everywhere.
fn scale01(value: f32, min: f32, max: f32) -> f32 {
    if max - min <= f32::EPSILON {
        0.0
    } else {
        (value - min) / (max - min)
    }
}

fn vector_to_blob(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn blob_to_vector(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|bytes| f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        .collect()
}

fn now_ms() -> i64 {
    bicycle_protocol::time::now_unix_ms()
}

/// Shared handle used by the HTTP state.
pub type SharedKbStore = Arc<KbStore>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_keep_paragraphs_and_split_long_ones() {
        let short = "第一段。\n\n第二段。";
        assert_eq!(chunk_text(short, 800, 120), vec!["第一段。\n第二段。"]);

        let long: String = "字".repeat(200);
        let chunks = chunk_text(&long, 64, 16);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.chars().count() <= 64));
        // The overlap repeats the tail of one window at the head of the next.
        let first: Vec<char> = chunks[0].chars().collect();
        let second: Vec<char> = chunks[1].chars().collect();
        assert_eq!(&first[48..64], &second[..16]);

        assert!(chunk_text("   \n\n ", 800, 120).is_empty());
    }

    #[test]
    fn vectors_roundtrip_and_normalize() {
        let mut vector = vec![3.0, 4.0];
        normalize(&mut vector);
        assert!((vector[0] - 0.6).abs() < 1e-6);
        assert!((vector[1] - 0.8).abs() < 1e-6);
        let blob = vector_to_blob(&vector);
        assert_eq!(blob_to_vector(&blob), vector);
    }

    #[tokio::test]
    async fn documents_are_stored_and_ranked() {
        let store = KbStore::open_in_memory().await.unwrap();
        let collection = store
            .create_collection("手册", "embed-model")
            .await
            .unwrap();

        let mut near = vec![1.0, 0.0, 0.0];
        normalize(&mut near);
        let mut far = vec![0.0, 1.0, 0.0];
        normalize(&mut far);
        store
            .add_document(
                &collection.id,
                "a.md",
                &[
                    ("关于自行车".to_owned(), near.clone()),
                    ("关于汽车".to_owned(), far),
                ],
            )
            .await
            .unwrap();

        let hits = store
            .search(&collection.id, "关于自行车", &near, 2)
            .await
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].text, "关于自行车");
        assert!(hits[0].score > hits[1].score);
        assert!(hits[0].score <= 1.0 + EXACT_PHRASE_BONUS);

        // The console can inspect what was stored, in chunk order.
        let document_id = hits[0].document_id.clone();
        let chunks = store.list_chunks(&document_id, 10, 0).await.unwrap();
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| chunk.text.as_str())
                .collect::<Vec<_>>(),
            vec!["关于自行车", "关于汽车"]
        );
        assert_eq!(chunks[0].chunk_index, 0);
        assert_eq!(chunks[0].dims, 3);
        assert_eq!(
            store.list_chunks(&document_id, 1, 1).await.unwrap()[0].text,
            "关于汽车"
        );

        // Deleting the collection cascades to documents and chunks.
        assert!(store.delete_collection(&collection.id).await.unwrap());
        assert!(
            store
                .search(&collection.id, "关于自行车", &near, 2)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
