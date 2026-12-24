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

use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use bicycle_protocol::time::now_unix_ms;
use serde::Serialize;
use sqlx::{Row, SqlitePool};

use super::score::{
    blob_to_vector, bm25, dot, min_max, normalize, scale01, tokenize, vector_to_blob,
};
use crate::db;

pub const DB_FILE: &str = "kb.db";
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

/// Why a knowledge base operation failed.
#[derive(Debug, thiserror::Error)]
pub enum KbError {
    #[error("knowledge base database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("knowledge base migration: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct KbDocument {
    pub id: String,
    pub collection_id: String,
    pub name: String,
    pub chunk_count: i64,
    pub created_at: i64,
}

/// One stored chunk of a document, without its vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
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
        let pool = db::connect_pool(path, 4).await?;
        Self::from_pool(pool).await
    }

    /// Ephemeral store for tests. One connection: every `:memory:` connection
    /// is a separate database.
    pub async fn open_in_memory() -> KbResult<Self> {
        let pool = db::in_memory_pool().await?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> KbResult<Self> {
        db::migrate(&pool).await?;
        Ok(Self {
            pool,
            last_ms: AtomicI64::new(now_unix_ms()),
        })
    }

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
        Ok(sqlx::query_as::<_, KbCollection>(
            "SELECT c.id, c.name, c.embedding_model, c.created_at,
                    (SELECT COUNT(*) FROM kb_documents d WHERE d.collection_id = c.id) AS document_count,
                    (SELECT COUNT(*) FROM kb_chunks k WHERE k.collection_id = c.id) AS chunk_count
             FROM kb_collections c WHERE c.id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn list_collections(&self) -> KbResult<Vec<KbCollection>> {
        Ok(sqlx::query_as::<_, KbCollection>(
            "SELECT c.id, c.name, c.embedding_model, c.created_at,
                    (SELECT COUNT(*) FROM kb_documents d WHERE d.collection_id = c.id) AS document_count,
                    (SELECT COUNT(*) FROM kb_chunks k WHERE k.collection_id = c.id) AS chunk_count
             FROM kb_collections c ORDER BY c.created_at DESC, c.id",
        )
        .fetch_all(&self.pool)
        .await?)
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

        // Every chunk in a collection must share one vector dimension so
        // cosine search never silently drops vectors from another model.
        let existing_dims =
            sqlx::query("SELECT dims FROM kb_chunks WHERE collection_id = ?1 LIMIT 1")
                .bind(collection_id)
                .fetch_optional(&mut *tx)
                .await?
                .map(|row| row.get::<i64, _>("dims") as usize);

        let mut dims: Option<usize> = existing_dims;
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
        Ok(sqlx::query_as::<_, KbDocument>(
            "SELECT d.id, d.collection_id, d.name, d.created_at,
                    (SELECT COUNT(*) FROM kb_chunks k WHERE k.document_id = d.id) AS chunk_count
             FROM kb_documents d
             WHERE d.collection_id = ?1
             ORDER BY d.created_at DESC, d.id",
        )
        .bind(collection_id)
        .fetch_all(&self.pool)
        .await?)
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
        Ok(sqlx::query_as::<_, KbChunk>(
            "SELECT id, document_id, chunk_index, text, dims
             FROM kb_chunks WHERE document_id = ?1
             ORDER BY chunk_index LIMIT ?2 OFFSET ?3",
        )
        .bind(document_id)
        .bind(limit.clamp(1, 500) as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await?)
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

/// Fresh prefixed id, e.g. `kb_1a2b…`.
fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", bicycle_protocol::session::new_request_id())
}

/// Shared handle used by the HTTP state.
pub type SharedKbStore = Arc<KbStore>;

#[cfg(test)]
mod tests {
    use super::EXACT_PHRASE_BONUS;
    use super::*;
    use crate::score::normalize;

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

    #[tokio::test]
    async fn rejects_documents_with_mismatched_vector_dims_in_same_collection() {
        let store = KbStore::open_in_memory().await.unwrap();
        let collection = store.create_collection("dims", "m").await.unwrap();
        store
            .add_document(&collection.id, "a.md", &[("甲".to_owned(), vec![0.1, 0.2])])
            .await
            .unwrap();
        let err = store
            .add_document(
                &collection.id,
                "b.md",
                &[("乙".to_owned(), vec![0.1, 0.2, 0.3])],
            )
            .await
            .expect_err("different dims must be rejected");
        assert!(matches!(
            err,
            KbError::DimensionMismatch {
                expected: 2,
                got: 3
            }
        ));
    }
}
