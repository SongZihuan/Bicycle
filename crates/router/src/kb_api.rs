//! HTTP surface of the private knowledge base assistant.
//!
//! - `/control/kb/*`: collection and document management for the desktop UI.
//! - `/v1/kb/query`: retrieval-augmented answer with citations, using the
//!   same worker pool and generation path as `/v1/chat/completions`.
//!
//! Ingestion embeds chunks through the worker embedding path, so a document
//! never leaves the LAN and no extra model runtime is needed.

use std::{collections::BTreeSet, time::Duration};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bicycle_protocol::{
    openai::Usage,
    v1::{ChatMessage, EmbedRequest, GenerateRequest, SamplingParams},
};
use serde::{Deserialize, Serialize};

use crate::{
    chat::{self, PumpEvent},
    control_api::authorize,
    embeddings_api::dispatch_embed,
    http::{AppState, chat_error_response, openai_error},
    kb::{
        DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP, DEFAULT_TOP_K, KbChunk, KbChunkHit,
        KbCollection, KbDocument, KbError, MAX_TOP_K, chunk_text, normalize,
    },
};

// ============================================================================
// Request and response shapes
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct CreateCollectionRequest {
    pub name: String,
    /// Model that embeds this collection's documents and queries.
    pub embedding_model: String,
}

#[derive(Debug, Deserialize)]
pub struct AddDocumentRequest {
    /// Display name, e.g. `员工手册.md`.
    pub name: String,
    /// Plain text or Markdown content.
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    #[serde(default)]
    pub top_k: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct ChunkQuery {
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct KbQueryRequest {
    /// Chat model that writes the answer.
    pub model: String,
    /// Collection searched for context.
    pub collection_id: String,
    pub query: String,
    #[serde(default)]
    pub top_k: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Extra system instructions appended after the citation rules.
    #[serde(default)]
    pub instructions: Option<String>,
}

/// One retrieved source backing an answer.
#[derive(Debug, Clone, Serialize)]
pub struct Citation {
    /// Marker used in the answer text, e.g. `[2]` → `2`.
    pub index: usize,
    pub chunk_id: i64,
    pub document_id: String,
    pub document_name: String,
    pub chunk_index: i64,
    pub score: f32,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct KbQueryResponse {
    pub answer: String,
    /// Sources cited by the answer; every retrieved source when the answer
    /// cites none (so a caller can still show what the model saw).
    pub citations: Vec<Citation>,
    pub usage: Option<Usage>,
    pub model: String,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub hits: Vec<KbChunkHit>,
}

// ============================================================================
// Control API: collections and documents
// ============================================================================

/// `GET /control/kb/collections`
pub async fn list_collections(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<KbCollection>>, Response> {
    authorize(&state, &headers)?;
    state
        .kb
        .list_collections()
        .await
        .map(Json)
        .map_err(kb_error)
}

/// `POST /control/kb/collections`
pub async fn create_collection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateCollectionRequest>,
) -> Result<Json<KbCollection>, Response> {
    authorize(&state, &headers)?;
    if req.name.trim().is_empty() || req.embedding_model.trim().is_empty() {
        return Err(control_error(
            StatusCode::BAD_REQUEST,
            "`name` and `embedding_model` must not be empty",
        ));
    }
    if state.repo.get(&req.embedding_model).is_none() {
        return Err(control_error(
            StatusCode::NOT_FOUND,
            format!("The model `{}` does not exist.", req.embedding_model),
        ));
    }
    state
        .kb
        .create_collection(req.name.trim(), req.embedding_model.trim())
        .await
        .map(Json)
        .map_err(kb_error)
}

/// `DELETE /control/kb/collections/{id}`
pub async fn delete_collection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    let deleted = state.kb.delete_collection(&id).await.map_err(kb_error)?;
    if !deleted {
        return Err(control_error(
            StatusCode::NOT_FOUND,
            format!("collection {id:?} not found"),
        ));
    }
    Ok(Json(serde_json::json!({ "deleted": id })))
}

/// `GET /control/kb/collections/{id}/documents`
pub async fn list_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(collection_id): Path<String>,
) -> Result<Json<Vec<KbDocument>>, Response> {
    authorize(&state, &headers)?;
    state
        .kb
        .list_documents(&collection_id)
        .await
        .map(Json)
        .map_err(kb_error)
}

/// `POST /control/kb/collections/{id}/documents`: chunk, embed and store.
pub async fn add_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Json(req): Json<AddDocumentRequest>,
) -> Result<Json<KbDocument>, Response> {
    authorize(&state, &headers)?;
    let collection = require_collection(&state, &collection_id).await?;
    if req.name.trim().is_empty() || req.content.trim().is_empty() {
        return Err(control_error(
            StatusCode::BAD_REQUEST,
            "`name` and `content` must not be empty",
        ));
    }
    let texts = chunk_text(&req.content, DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP);
    if texts.is_empty() {
        return Err(control_error(StatusCode::BAD_REQUEST, "no text to ingest"));
    }
    let vectors = embed_inputs(&state, &collection.embedding_model, texts.clone()).await?;
    let chunks: Vec<(String, Vec<f32>)> = texts
        .into_iter()
        .zip(vectors)
        .map(|(text, mut vector)| {
            normalize(&mut vector);
            (text, vector)
        })
        .collect();
    state
        .kb
        .add_document(&collection_id, req.name.trim(), &chunks)
        .await
        .map(Json)
        .map_err(kb_error)
}

/// `GET /control/kb/documents/{id}/chunks`: what was stored, in chunk order.
pub async fn list_chunks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(document_id): Path<String>,
    Query(query): Query<ChunkQuery>,
) -> Result<Json<Vec<KbChunk>>, Response> {
    authorize(&state, &headers)?;
    state
        .kb
        .list_chunks(
            &document_id,
            query.limit.unwrap_or(200),
            query.offset.unwrap_or(0),
        )
        .await
        .map(Json)
        .map_err(kb_error)
}

/// `DELETE /control/kb/documents/{id}`
pub async fn delete_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    let deleted = state.kb.delete_document(&id).await.map_err(kb_error)?;
    if !deleted {
        return Err(control_error(
            StatusCode::NOT_FOUND,
            format!("document {id:?} not found"),
        ));
    }
    Ok(Json(serde_json::json!({ "deleted": id })))
}

/// `POST /control/kb/collections/{id}/search`: retrieval only (UI preview).
pub async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Json(req): Json<SearchRequest>,
) -> Result<Json<SearchResponse>, Response> {
    authorize(&state, &headers)?;
    let collection = require_collection(&state, &collection_id).await?;
    if req.query.trim().is_empty() {
        return Err(control_error(StatusCode::BAD_REQUEST, "`query` is empty"));
    }
    let mut vector = embed_one(&state, &collection.embedding_model, &req.query).await?;
    normalize(&mut vector);
    let top_k = req.top_k.unwrap_or(DEFAULT_TOP_K).clamp(1, MAX_TOP_K);
    let hits = state
        .kb
        .search(&collection_id, &req.query, &vector, top_k)
        .await
        .map_err(kb_error)?;
    Ok(Json(SearchResponse { hits }))
}

// ============================================================================
// /v1: answer with citations
// ============================================================================

/// `POST /control/kb/query`: the console's pairing-token variant of
/// `/v1/kb/query`, so the desktop UI can ask questions without an API key.
pub async fn console_query(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<KbQueryRequest>,
) -> Response {
    if let Err(response) = authorize(&state, &headers) {
        return response;
    }
    query(State(state), Json(req)).await
}

/// `POST /v1/kb/query`: retrieve from a collection, answer with citations.
pub async fn query(State(state): State<AppState>, Json(mut req): Json<KbQueryRequest>) -> Response {
    // `"model": "auto"` runs the routing policy before model validation.
    let mut preferred_device = None;
    if req.model == crate::routing::AUTO_MODEL {
        match crate::routing::resolve(&state, &req.query, &req.model).await {
            Ok(Some(decision)) => {
                tracing::info!(
                    target: "bicycle::routing",
                    intent = %decision.intent,
                    model = %decision.model,
                    classifier = decision.classifier,
                    classifier_ms = decision.classifier_ms,
                    "routed KB query"
                );
                req.model = decision.model;
                preferred_device = decision.device;
            }
            Ok(None) => {}
            Err(err) => {
                return openai_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    err,
                    Some("model"),
                    Some("routing_failed"),
                );
            }
        }
    }
    if state.repo.get(&req.model).is_none() {
        return openai_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            format!("The model `{}` does not exist.", req.model),
            Some("model"),
            Some("model_not_found"),
        );
    }
    if req.query.trim().is_empty() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`query` must not be empty.",
            Some("query"),
            Some("missing_required_parameter"),
        );
    }
    let collection = match state.kb.get_collection(&req.collection_id).await {
        Ok(Some(collection)) => collection,
        Ok(None) => {
            return openai_error(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                format!("Knowledge base {:?} does not exist.", req.collection_id),
                Some("collection_id"),
                Some("collection_not_found"),
            );
        }
        Err(err) => return kb_error(err),
    };

    // Embed on a worker, then rank the collection.
    let mut query_vector = match embed_one(&state, &collection.embedding_model, &req.query).await {
        Ok(vector) => vector,
        Err(response) => return response,
    };
    normalize(&mut query_vector);
    let top_k = req.top_k.unwrap_or(DEFAULT_TOP_K).clamp(1, MAX_TOP_K);
    let hits = match state
        .kb
        .search(&collection.id, &req.query, &query_vector, top_k)
        .await
    {
        Ok(hits) => hits,
        Err(err) => return kb_error(err),
    };
    if hits.is_empty() {
        return Json(KbQueryResponse {
            answer: String::new(),
            citations: Vec::new(),
            usage: None,
            model: req.model,
        })
        .into_response();
    }

    // A phone has a single KV slot: one query at a time per collection.
    let session_id = format!("kb-query-{}", collection.id);
    let Some(_session_guard) = state.runtimes.try_lock(&session_id).await else {
        return openai_error(
            StatusCode::CONFLICT,
            "invalid_request_error",
            "Another knowledge base query is already running for this collection.",
            None,
            Some("session_busy"),
        );
    };

    let worker_request = GenerateRequest {
        session_id: session_id.clone(),
        model_id: req.model.clone(),
        messages: rag_messages(&req.query, &hits, req.instructions.as_deref()),
        sampling: Some(SamplingParams {
            temperature: req.temperature.unwrap_or(0.2),
            top_p: state.config.api.sampling.top_p,
            top_k: state.config.api.sampling.top_k,
            repeat_penalty: state.config.api.sampling.repeat_penalty,
            seed: 0,
            max_tokens: req
                .max_tokens
                .unwrap_or(1024)
                .min(state.config.api.default_max_tokens.max(1)),
        }),
        grammar_gbnf: String::new(),
        chat_template_override: String::new(),
    };

    let dispatched = match chat::dispatch_chat_with(
        &state,
        &session_id,
        &worker_request,
        preferred_device.as_deref(),
    )
    .await
    {
        Ok(dispatched) => dispatched,
        Err(err) => return chat_error_response(err),
    };
    let mut generation = dispatched.generation;

    let mut answer = String::new();
    let mut timeout = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);
    let usage = loop {
        match chat::next_event(&mut generation, timeout).await {
            PumpEvent::Started { .. } => timeout = token_timeout,
            PumpEvent::Token(token) => {
                timeout = token_timeout;
                answer.push_str(&token);
            }
            PumpEvent::Finished { usage, .. } => break usage,
            PumpEvent::Failed { code, message } => {
                return openai_error(
                    StatusCode::BAD_GATEWAY,
                    "server_error",
                    format!("worker error ({code}): {message}"),
                    None,
                    Some("worker_error"),
                );
            }
            PumpEvent::Timeout => {
                return openai_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "server_error",
                    "The worker did not answer in time.",
                    None,
                    Some("worker_timeout"),
                );
            }
            PumpEvent::Disconnected => {
                return openai_error(
                    StatusCode::BAD_GATEWAY,
                    "server_error",
                    "The worker connection closed.",
                    None,
                    Some("worker_disconnected"),
                );
            }
        }
    };

    Json(KbQueryResponse {
        citations: select_citations(&answer, &hits),
        answer,
        usage: Some(usage),
        model: req.model,
    })
    .into_response()
}

// ============================================================================
// Helpers
// ============================================================================

/// Embed one text on whichever worker runs `model`.
async fn embed_one(state: &AppState, model: &str, text: &str) -> Result<Vec<f32>, Response> {
    embed_inputs(state, model, vec![text.to_owned()])
        .await
        .map(|mut vectors| vectors.remove(0))
}

/// Embed a batch on whichever worker runs `model`, in input order.
async fn embed_inputs(
    state: &AppState,
    model: &str,
    inputs: Vec<String>,
) -> Result<Vec<Vec<f32>>, Response> {
    let request = EmbedRequest {
        model_id: model.to_owned(),
        inputs,
    };
    match dispatch_embed(state, &request).await {
        Ok(response) => {
            let mut frames = response.embeddings;
            frames.sort_by_key(|frame| frame.index);
            Ok(frames.into_iter().map(|frame| frame.vector).collect())
        }
        Err(err) => Err(chat_error_response(err)),
    }
}

async fn require_collection(state: &AppState, id: &str) -> Result<KbCollection, Response> {
    state
        .kb
        .get_collection(id)
        .await
        .map_err(kb_error)?
        .ok_or_else(|| {
            control_error(
                StatusCode::NOT_FOUND,
                format!("collection {id:?} not found"),
            )
        })
}

/// Prompt with numbered sources; markers match [`Citation::index`].
fn rag_messages(query: &str, hits: &[KbChunkHit], instructions: Option<&str>) -> Vec<ChatMessage> {
    let mut system = String::from(
        "你是「Bicycle 私有知识库助手」，一个严谨的企业文档问答助手。\n\
         只允许依据【参考资料】回答问题，不得使用资料以外的知识，也不得编造。\n\
         回答规则：\n\
         1. 引用资料中的事实时，在句末标注资料编号，如 [1] 或 [1][3]。\n\
         2. 资料不足以回答时，直接说明「资料中没有相关信息」，并指出还缺什么。\n\
         3. 使用与用户问题相同的语言，先给结论，再给依据，保持简洁。",
    );
    if let Some(instructions) = instructions.map(str::trim).filter(|s| !s.is_empty()) {
        system.push('\n');
        system.push_str(instructions);
    }
    system.push_str("\n\n【参考资料】\n");
    for (index, hit) in hits.iter().enumerate() {
        system.push_str(&format!(
            "[{}] 来源：{}（片段 {}）\n{}\n\n",
            index + 1,
            hit.document_name,
            hit.chunk_index,
            hit.text.trim()
        ));
    }
    vec![
        ChatMessage {
            role: "system".to_owned(),
            content: system,
        },
        ChatMessage {
            role: "user".to_owned(),
            content: query.to_owned(),
        },
    ]
}

/// Keep the sources the answer cites; fall back to every source when it
/// cites none, so the caller always sees what the model was given.
fn select_citations(answer: &str, hits: &[KbChunkHit]) -> Vec<Citation> {
    let cited = cited_indexes(answer);
    hits.iter()
        .enumerate()
        .filter(|(index, _)| cited.is_empty() || cited.contains(&(index + 1)))
        .map(|(index, hit)| Citation {
            index: index + 1,
            chunk_id: hit.chunk_id,
            document_id: hit.document_id.clone(),
            document_name: hit.document_name.clone(),
            chunk_index: hit.chunk_index,
            score: hit.score,
            text: hit.text.clone(),
        })
        .collect()
}

/// `[n]` markers in an answer, capped so a malformed number cannot overflow.
fn cited_indexes(answer: &str) -> BTreeSet<usize> {
    let bytes = answer.as_bytes();
    let mut indexes = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut j = i + 1;
            let mut number = 0usize;
            let mut digits = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() && digits < 4 {
                number = number * 10 + (bytes[j] - b'0') as usize;
                j += 1;
                digits += 1;
            }
            if digits > 0 && j < bytes.len() && bytes[j] == b']' {
                indexes.insert(number);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    indexes
}

fn control_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

fn kb_error(err: KbError) -> Response {
    match err {
        KbError::CollectionNotFound(id) => control_error(
            StatusCode::NOT_FOUND,
            format!("collection {id:?} not found"),
        ),
        KbError::DocumentNotFound(id) => {
            control_error(StatusCode::NOT_FOUND, format!("document {id:?} not found"))
        }
        KbError::DimensionMismatch { expected, got } => control_error(
            StatusCode::BAD_REQUEST,
            format!("embedding dimension mismatch: expected {expected}, got {got}"),
        ),
        KbError::Db(err) => control_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        KbError::Io(err) => control_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(index: i64, name: &str) -> KbChunkHit {
        KbChunkHit {
            chunk_id: index,
            document_id: format!("doc_{index}"),
            document_name: name.to_owned(),
            chunk_index: index,
            text: format!("chunk {index}"),
            score: 0.5,
        }
    }

    #[test]
    fn citation_markers_are_parsed() {
        let hits = vec![hit(1, "a.md"), hit(2, "b.md"), hit(3, "c.md")];
        let citations = select_citations("结论如下 [2]。另见 [1][2]，[99] 不存在。", &hits);
        assert_eq!(
            citations.iter().map(|c| c.index).collect::<Vec<_>>(),
            vec![1, 2]
        );

        // No marker at all: every retrieved source is returned.
        assert_eq!(select_citations("没有标注", &hits).len(), 3);
        // Malformed brackets are ignored.
        assert!(cited_indexes("[abc] [] [1234567890123]").is_empty());
    }

    #[test]
    fn rag_prompt_numbers_sources() {
        let hits = vec![hit(1, "a.md"), hit(2, "b.md")];
        let messages = rag_messages("问题", &hits, Some("更简洁"));
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert!(messages[0].content.contains("[1] 来源：a.md"));
        assert!(messages[0].content.contains("[2] 来源：b.md"));
        assert!(messages[0].content.contains("更简洁"));
        assert_eq!(messages[1].content, "问题");
    }
}
