//! Knowledge base ingestion, retrieval and RAG orchestration (domain layer).
//!
//! These functions embed texts on the worker pool, query [`KbStore`] and run
//! the cited-answer generation, returning plain domain types and errors. HTTP
//! status codes and JSON error envelopes are left to `api::errors`.

use std::{collections::BTreeSet, time::Duration};

use bicycle_protocol::{
    openai::Usage,
    v1::{ChatMessage, EmbedRequest, GenerateRequest, SamplingParams},
};
use serde::{Deserialize, Serialize};

use std::sync::Arc;

use crate::{
    config::RouterConfig,
    control::repo::ModelRepository,
    conversations::service::SessionRuntimes,
    inference::{
        InferenceContext,
        chat::{self, ChatError, PumpEvent},
        embeddings::{EmbedError, dispatch_embed},
        routing,
    },
    kb::KbStore,
    kb::{
        DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP, chunk_text, normalize,
        store::{DEFAULT_TOP_K, KbChunkHit, KbCollection, KbDocument, KbError, MAX_TOP_K},
    },
};

/// Dependencies for KB ingestion, retrieval and RAG query execution.
#[derive(Clone)]
pub struct KbContext {
    pub config: Arc<RouterConfig>,
    pub kb: Arc<KbStore>,
    pub repo: Arc<ModelRepository>,
    pub runtimes: SessionRuntimes,
    pub inference: InferenceContext,
}

// ============================================================================
// Request / response DTOs (shared by /control and /v1 adapters)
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

/// Domain failure of a knowledge-base operation.
#[derive(Debug, thiserror::Error)]
pub enum KbServiceError {
    #[error("{message}")]
    InvalidInput {
        message: String,
        param: Option<&'static str>,
        code: Option<&'static str>,
    },
    #[error("The model `{model}` does not exist.")]
    ModelNotFound { model: String, openai: bool },
    #[error("{message}")]
    CollectionNotFound { message: String, openai: bool },
    #[error(transparent)]
    Kb(#[from] KbError),
    #[error(transparent)]
    Chat(#[from] ChatError),
    #[error(transparent)]
    Embed(#[from] EmbedError),
    #[error("Another knowledge base query is already running for this collection.")]
    SessionBusy,
    #[error("worker error ({code}): {message}")]
    WorkerFailed { code: i32, message: String },
    #[error("The worker did not answer in time.")]
    Timeout,
    #[error("The worker connection closed.")]
    Disconnected,
}

fn bad_input(message: impl Into<String>) -> KbServiceError {
    KbServiceError::InvalidInput {
        message: message.into(),
        param: None,
        code: None,
    }
}

/// Fetch a collection or fail with a domain 404 (`/control` wording).
async fn require_collection(ctx: &KbContext, id: &str) -> Result<KbCollection, KbServiceError> {
    ctx.kb
        .get_collection(id)
        .await?
        .ok_or_else(|| KbServiceError::CollectionNotFound {
            message: format!("collection {id:?} not found"),
            openai: false,
        })
}

/// Embed a batch on whichever worker runs `model`, in input order.
async fn embed_inputs(
    ctx: &KbContext,
    model: &str,
    inputs: Vec<String>,
) -> Result<Vec<Vec<f32>>, KbServiceError> {
    let request = EmbedRequest {
        model_id: model.to_owned(),
        inputs,
    };
    let response = dispatch_embed(&ctx.inference, &request).await?;
    let mut frames = response.embeddings;
    frames.sort_by_key(|frame| frame.index);
    Ok(frames.into_iter().map(|frame| frame.vector).collect())
}

/// Embed one text on whichever worker runs `model`.
async fn embed_one(ctx: &KbContext, model: &str, text: &str) -> Result<Vec<f32>, KbServiceError> {
    let mut vectors = embed_inputs(ctx, model, vec![text.to_owned()]).await?;
    if vectors.is_empty() {
        return Err(KbServiceError::WorkerFailed {
            code: 0,
            message: "the worker returned no embedding".into(),
        });
    }
    Ok(vectors.remove(0))
}

/// Embed `query` with the collection's embedding model and rank its chunks.
///
/// Pure retrieval shared by the search preview, RAG query and `kb_search` tool.
pub async fn retrieve(
    ctx: &KbContext,
    collection: &KbCollection,
    query: &str,
    top_k: usize,
) -> Result<Vec<KbChunkHit>, KbServiceError> {
    let mut vector = embed_one(ctx, &collection.embedding_model, query).await?;
    normalize(&mut vector);
    let top_k = top_k.clamp(1, MAX_TOP_K);
    Ok(ctx.kb.search(&collection.id, query, &vector, top_k).await?)
}

/// Validate and create a collection.
pub async fn create_collection(
    ctx: &KbContext,
    name: &str,
    embedding_model: &str,
) -> Result<KbCollection, KbServiceError> {
    if name.trim().is_empty() || embedding_model.trim().is_empty() {
        return Err(bad_input("`name` and `embedding_model` must not be empty"));
    }
    if ctx.repo.get(embedding_model).is_none() {
        return Err(KbServiceError::ModelNotFound {
            model: embedding_model.to_owned(),
            openai: false,
        });
    }
    Ok(ctx
        .kb
        .create_collection(name.trim(), embedding_model.trim())
        .await?)
}

/// Chunk, embed and store a document in a collection.
pub async fn add_document(
    ctx: &KbContext,
    collection_id: &str,
    name: &str,
    content: &str,
) -> Result<KbDocument, KbServiceError> {
    let collection = require_collection(ctx, collection_id).await?;
    if name.trim().is_empty() || content.trim().is_empty() {
        return Err(bad_input("`name` and `content` must not be empty"));
    }
    let texts = chunk_text(content, DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP);
    if texts.is_empty() {
        return Err(bad_input("no text to ingest"));
    }
    let vectors = embed_inputs(ctx, &collection.embedding_model, texts.clone()).await?;
    let chunks: Vec<(String, Vec<f32>)> = texts
        .into_iter()
        .zip(vectors)
        .map(|(text, mut vector)| {
            normalize(&mut vector);
            (text, vector)
        })
        .collect();
    Ok(ctx
        .kb
        .add_document(collection_id, name.trim(), &chunks)
        .await?)
}

/// Retrieval-only preview for the console UI.
pub async fn search(
    ctx: &KbContext,
    collection_id: &str,
    query: &str,
    top_k: Option<usize>,
) -> Result<Vec<KbChunkHit>, KbServiceError> {
    let collection = require_collection(ctx, collection_id).await?;
    if query.trim().is_empty() {
        return Err(bad_input("`query` is empty"));
    }
    let top_k = top_k.unwrap_or(DEFAULT_TOP_K).clamp(1, MAX_TOP_K);
    retrieve(ctx, &collection, query, top_k).await
}

/// Retrieve context from a collection and generate an answer with citations.
pub async fn query(
    ctx: &KbContext,
    mut req: KbQueryRequest,
) -> Result<KbQueryResponse, KbServiceError> {
    // `"model": "auto"` runs the routing policy before model validation.
    let mut preferred_device = None;
    if req.model == routing::AUTO_MODEL {
        match routing::resolve(&ctx.inference, &req.query, &req.model).await {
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
                return Err(KbServiceError::InvalidInput {
                    message: err.to_string(),
                    param: Some("model"),
                    code: Some("routing_failed"),
                });
            }
        }
    }
    if ctx.repo.get(&req.model).is_none() {
        return Err(KbServiceError::ModelNotFound {
            model: req.model.clone(),
            openai: true,
        });
    }
    if req.query.trim().is_empty() {
        return Err(KbServiceError::InvalidInput {
            message: "`query` must not be empty.".into(),
            param: Some("query"),
            code: Some("missing_required_parameter"),
        });
    }
    let collection = ctx
        .kb
        .get_collection(&req.collection_id)
        .await?
        .ok_or_else(|| KbServiceError::CollectionNotFound {
            message: format!("Knowledge base {:?} does not exist.", req.collection_id),
            openai: true,
        })?;

    let top_k = req.top_k.unwrap_or(DEFAULT_TOP_K).clamp(1, MAX_TOP_K);
    let hits = retrieve(ctx, &collection, &req.query, top_k).await?;
    if hits.is_empty() {
        return Ok(KbQueryResponse {
            answer: String::new(),
            citations: Vec::new(),
            usage: None,
            model: req.model,
        });
    }

    // A phone has a single KV slot: one query at a time per collection.
    let session_id = format!("kb-query-{}", collection.id);
    let Some(_session_guard) = ctx.runtimes.try_lock(&session_id).await else {
        return Err(KbServiceError::SessionBusy);
    };

    let worker_request = GenerateRequest {
        session_id: session_id.clone(),
        model_id: req.model.clone(),
        messages: rag_messages(&req.query, &hits, req.instructions.as_deref()),
        sampling: Some(SamplingParams {
            temperature: req.temperature.unwrap_or(0.2),
            top_p: ctx.config.api.sampling.top_p,
            top_k: ctx.config.api.sampling.top_k,
            repeat_penalty: ctx.config.api.sampling.repeat_penalty,
            seed: 0,
            max_tokens: req
                .max_tokens
                .unwrap_or(1024)
                .min(ctx.config.api.default_max_tokens.max(1)),
        }),
        grammar_gbnf: String::new(),
        chat_template_override: String::new(),
    };

    let dispatched = chat::dispatch_chat_with(
        &ctx.inference,
        &session_id,
        &worker_request,
        preferred_device.as_deref(),
    )
    .await?;
    let mut generation = dispatched.generation;

    let mut answer = String::new();
    let mut timeout = Duration::from_secs(ctx.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(ctx.config.api.token_timeout_secs);
    let usage = loop {
        match chat::next_event(&mut generation, timeout).await {
            PumpEvent::Started { .. } => timeout = token_timeout,
            PumpEvent::Token(token) => {
                timeout = token_timeout;
                answer.push_str(&token);
            }
            PumpEvent::Finished { usage, .. } => break usage,
            PumpEvent::Failed { code, message } => {
                return Err(KbServiceError::WorkerFailed { code, message });
            }
            PumpEvent::Timeout => return Err(KbServiceError::Timeout),
            PumpEvent::Disconnected => return Err(KbServiceError::Disconnected),
        }
    };

    Ok(KbQueryResponse {
        citations: select_citations(&answer, &hits),
        answer,
        usage: Some(usage),
        model: req.model,
    })
}

// ============================================================================
// Prompt & citation helpers (pure, unit-tested)
// ============================================================================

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

#[cfg(test)]
mod tests {
    use super::cited_indexes;
    use super::rag_messages;
    use super::select_citations;
    use crate::kb::store::KbChunkHit;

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
