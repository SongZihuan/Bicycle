//! Knowledge base ingestion, retrieval and RAG orchestration (domain layer).
//!
//! These functions embed texts through [`KbHost`], query [`KbStore`] and run
//! the cited-answer generation, returning plain domain types and errors. HTTP
//! status codes and JSON error envelopes are left to the embedder's HTTP layer.

use std::{collections::BTreeSet, future::Future, sync::Arc, time::Duration};

use bicycle_protocol::{
    openai::Usage,
    v1::{ChatMessage, SamplingParams},
};
use serde::{Deserialize, Serialize};

use crate::{
    DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP, chunk_text, normalize,
    store::{DEFAULT_TOP_K, KbChunkHit, KbCollection, KbDocument, KbError, KbStore, MAX_TOP_K},
};

/// Default sampling and timeout settings for RAG generation.
#[derive(Debug, Clone)]
pub struct KbServiceConfig {
    pub default_max_tokens: u32,
    pub top_p: f32,
    pub top_k: u32,
    pub repeat_penalty: f32,
    pub ttft_timeout: Duration,
    pub token_timeout: Duration,
    /// Model name that triggers host-side routing (`"auto"` on Bicycle).
    pub auto_model: String,
}

/// Model and preferred device chosen by host-side routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbRouteDecision {
    pub model: String,
    pub device: Option<String>,
}

/// OpenAI-shaped error returned by the model host, without HTTP dependencies.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct KbUpstreamError {
    pub status: u16,
    pub kind: String,
    pub message: String,
    pub param: Option<String>,
    pub code: Option<String>,
}

/// Events observed while pumping a worker's generation stream.
#[derive(Debug, Clone, PartialEq)]
pub enum KbPumpEvent {
    Started { prompt_tokens: u32 },
    Token(String),
    Finished { usage: Usage },
    Failed { code: i32, message: String },
    Timeout,
    Disconnected,
}

/// A running generation whose next meaningful event can be awaited.
#[allow(async_fn_in_trait)]
pub trait KbGeneration: Send {
    /// Read the next token/lifecycle event within `timeout`.
    async fn next_event(&mut self, timeout: Duration) -> KbPumpEvent;
}

/// Failure of host-side `"auto"` model routing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct KbRouteError(pub String);

/// Model capabilities the knowledge base needs from its embedder (e.g. router).
pub trait KbHost: Send + Sync {
    type Generation: KbGeneration;
    /// Lock guard keeping a KB session single-flight until dropped.
    type SessionGuard: Send;

    /// Whether `model` is present in the model catalog.
    fn has_model(&self, model: &str) -> bool;

    /// Whether `model` is present in the catalog and is an embedding model.
    ///
    /// Defaults to [`has_model`](Self::has_model) for hosts without typed catalogs.
    fn has_embedding_model(&self, model: &str) -> bool {
        self.has_model(model)
    }

    /// Stable default embedding model id used when a caller leaves
    /// `embedding_model` empty or sets `"auto"`. Must NOT depend on whichever
    /// model happens to be loaded on a worker right now.
    fn default_embedding_model(&self) -> Option<String> {
        None
    }

    /// Ensure the embedding model's local runner is starting (and model file
    /// downloading if configured) before ingest/query. Default is a no-op for
    /// hosts that run embeddings remotely without model lifecycle control.
    fn ensure_embedding_model(
        &self,
        _model: &str,
    ) -> impl Future<Output = Result<(), KbUpstreamError>> + Send {
        async { Ok(()) }
    }

    /// Route `auto_model` to a concrete model.
    fn resolve_auto(
        &self,
        query: &str,
    ) -> impl Future<Output = Result<Option<KbRouteDecision>, KbRouteError>> + Send;

    /// Try to take the session's single-flight lock (`None` if already held).
    fn try_lock_session(
        &self,
        session_id: &str,
    ) -> impl Future<Output = Option<Self::SessionGuard>> + Send;

    /// Embed a batch of texts on whichever worker runs `model`, in input order.
    fn embed(
        &self,
        model: &str,
        inputs: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Vec<f32>>, KbUpstreamError>> + Send;

    /// Place a chat request on a worker and return its generation stream.
    fn start_chat(
        &self,
        session_id: &str,
        model: &str,
        messages: Vec<ChatMessage>,
        sampling: SamplingParams,
        preferred_device: Option<String>,
    ) -> impl Future<Output = Result<Self::Generation, KbUpstreamError>> + Send;
}

/// Dependencies for KB ingestion, retrieval and RAG query execution.
#[derive(Clone)]
pub struct KbContext<H: KbHost> {
    pub config: KbServiceConfig,
    pub kb: Arc<KbStore>,
    pub host: Arc<H>,
}

// ============================================================================
// Request / response DTOs (shared by /control and /v1 adapters)
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct CreateCollectionRequest {
    pub name: String,
    /// Model that embeds this collection's documents and queries. Omit, send
    /// `""` or send `"auto"` to use the router's pinned default embedding model.
    #[serde(default)]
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
    Upstream(#[from] KbUpstreamError),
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
async fn require_collection<H: KbHost>(
    ctx: &KbContext<H>,
    id: &str,
) -> Result<KbCollection, KbServiceError> {
    ctx.kb
        .get_collection(id)
        .await?
        .ok_or_else(|| KbServiceError::CollectionNotFound {
            message: format!("collection {id:?} not found"),
            openai: false,
        })
}

/// Embed a batch on whichever worker runs `model`, in input order.
/// Embed one text on whichever worker runs `model`.
async fn embed_one<H: KbHost>(
    ctx: &KbContext<H>,
    model: &str,
    text: &str,
) -> Result<Vec<f32>, KbServiceError> {
    let mut vectors = ctx.host.embed(model, vec![text.to_owned()]).await?;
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
/// Pure retrieval shared by the search preview and RAG query.
pub async fn retrieve<H: KbHost>(
    ctx: &KbContext<H>,
    collection: &KbCollection,
    query: &str,
    top_k: usize,
) -> Result<Vec<KbChunkHit>, KbServiceError> {
    ctx.host
        .ensure_embedding_model(&collection.embedding_model)
        .await?;
    let mut vector = embed_one(ctx, &collection.embedding_model, query).await?;
    normalize(&mut vector);
    let top_k = top_k.clamp(1, MAX_TOP_K);
    Ok(ctx.kb.search(&collection.id, query, &vector, top_k).await?)
}

/// Validate and create a collection.
/// Validate and create a collection.
///
/// `embedding_model` may be omitted/empty/`"auto"` on the HTTP layer, which
/// binds the collection to the host's pinned default embedding model. Once
/// created, `kb_collections.embedding_model` never changes: vectors of two
/// embedding models live in incompatible spaces and must not be mixed.
pub async fn create_collection<H: KbHost>(
    ctx: &KbContext<H>,
    name: &str,
    embedding_model: &str,
) -> Result<KbCollection, KbServiceError> {
    if name.trim().is_empty() {
        return Err(bad_input("`name` must not be empty"));
    }
    let requested = embedding_model.trim();
    let resolved = if requested.is_empty() || requested == ctx.config.auto_model {
        ctx.host
            .default_embedding_model()
            .ok_or_else(|| KbServiceError::ModelNotFound {
                model: "default-embedding".to_owned(),
                openai: false,
            })?
    } else {
        requested.to_owned()
    };
    if !ctx.host.has_embedding_model(&resolved) {
        return Err(KbServiceError::ModelNotFound {
            model: resolved,
            openai: false,
        });
    }
    // Best-effort pre-start of local embedding model / auto-download. Creation
    // itself succeeds even while a large GGUF is still downloading; document
    // ingestion waits for readiness via `ensure_embedding_model`.
    if let Err(err) = ctx.host.ensure_embedding_model(&resolved).await {
        tracing::info!(
            model = %resolved,
            reason = %err.message,
            "embedding model start/download started at collection creation"
        );
    }
    Ok(ctx.kb.create_collection(name.trim(), &resolved).await?)
}

/// Chunk, embed and store a document in a collection.
pub async fn add_document<H: KbHost>(
    ctx: &KbContext<H>,
    collection_id: &str,
    name: &str,
    content: &str,
) -> Result<KbDocument, KbServiceError> {
    let collection = require_collection(ctx, collection_id).await?;
    if name.trim().is_empty() || content.trim().is_empty() {
        return Err(bad_input("`name` and `content` must not be empty"));
    }
    // 1. Chunk first on the router; 2. make sure the local embedding model is
    // started; 3. embed every chunk and store vectors atomically.
    let texts = chunk_text(content, DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP);
    if texts.is_empty() {
        return Err(bad_input("no text to ingest"));
    }
    ctx.host
        .ensure_embedding_model(&collection.embedding_model)
        .await?;
    let vectors = ctx
        .host
        .embed(&collection.embedding_model, texts.clone())
        .await?;
    if vectors.len() != texts.len() || vectors.iter().any(|v| v.is_empty()) {
        return Err(KbServiceError::WorkerFailed {
            code: 0,
            message: format!(
                "embedding model `{}` returned {} vectors (or empty vector) for {} chunks; refusing partial ingestion",
                collection.embedding_model,
                vectors.len(),
                texts.len()
            ),
        });
    }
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
pub async fn search<H: KbHost>(
    ctx: &KbContext<H>,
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
pub async fn query<H: KbHost>(
    ctx: &KbContext<H>,
    mut req: KbQueryRequest,
) -> Result<KbQueryResponse, KbServiceError> {
    // `"model": "auto"` runs the routing policy before model validation.
    let mut preferred_device = None;
    if req.model == ctx.config.auto_model {
        match ctx.host.resolve_auto(&req.query).await {
            Ok(Some(decision)) => {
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
    if !ctx.host.has_model(&req.model) {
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
    let Some(_session_guard) = ctx.host.try_lock_session(&session_id).await else {
        return Err(KbServiceError::SessionBusy);
    };

    let sampling = SamplingParams {
        temperature: req.temperature.unwrap_or(0.2),
        top_p: ctx.config.top_p,
        top_k: ctx.config.top_k,
        repeat_penalty: ctx.config.repeat_penalty,
        seed: 0,
        max_tokens: req
            .max_tokens
            .unwrap_or(1024)
            .min(ctx.config.default_max_tokens.max(1)),
    };

    let mut generation = ctx
        .host
        .start_chat(
            &session_id,
            &req.model,
            rag_messages(&req.query, &hits, req.instructions.as_deref()),
            sampling,
            preferred_device,
        )
        .await?;

    let mut answer = String::new();
    let mut timeout = ctx.config.ttft_timeout;
    let token_timeout = ctx.config.token_timeout;
    let usage = loop {
        match generation.next_event(timeout).await {
            KbPumpEvent::Started { .. } => timeout = token_timeout,
            KbPumpEvent::Token(token) => {
                timeout = token_timeout;
                answer.push_str(&token);
            }
            KbPumpEvent::Finished { usage } => break usage,
            KbPumpEvent::Failed { code, message } => {
                return Err(KbServiceError::WorkerFailed { code, message });
            }
            KbPumpEvent::Timeout => return Err(KbServiceError::Timeout),
            KbPumpEvent::Disconnected => return Err(KbServiceError::Disconnected),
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
    use super::{cited_indexes, rag_messages, select_citations};
    use crate::store::KbChunkHit;
    use crate::store::KbStore;
    use bicycle_protocol::v1::{ChatMessage, SamplingParams};
    use std::{sync::Arc, time::Duration};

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

    struct MockGen {
        events: std::collections::VecDeque<super::KbPumpEvent>,
    }

    impl super::KbGeneration for MockGen {
        async fn next_event(&mut self, _timeout: Duration) -> super::KbPumpEvent {
            self.events
                .pop_front()
                .unwrap_or(super::KbPumpEvent::Timeout)
        }
    }

    struct MockHost {
        lock: Arc<tokio::sync::Mutex<()>>,
    }

    impl super::KbHost for MockHost {
        type Generation = MockGen;
        type SessionGuard = tokio::sync::OwnedMutexGuard<()>;

        fn has_model(&self, model: &str) -> bool {
            model != "missing-model"
        }

        fn has_embedding_model(&self, model: &str) -> bool {
            model == "embed-model"
        }

        fn default_embedding_model(&self) -> Option<String> {
            Some("embed-model".to_owned())
        }

        async fn resolve_auto(
            &self,
            _query: &str,
        ) -> Result<Option<super::KbRouteDecision>, super::KbRouteError> {
            Ok(Some(super::KbRouteDecision {
                model: "chat-model".to_owned(),
                device: None,
            }))
        }

        async fn try_lock_session(&self, _session_id: &str) -> Option<Self::SessionGuard> {
            self.lock.clone().try_lock_owned().ok()
        }

        async fn embed(
            &self,
            _model: &str,
            inputs: Vec<String>,
        ) -> Result<Vec<Vec<f32>>, super::KbUpstreamError> {
            Ok(inputs.iter().map(|_| vec![1.0, 0.0]).collect())
        }

        async fn start_chat(
            &self,
            _session_id: &str,
            _model: &str,
            _messages: Vec<ChatMessage>,
            _sampling: SamplingParams,
            _preferred_device: Option<String>,
        ) -> Result<Self::Generation, super::KbUpstreamError> {
            Ok(MockGen {
                events: [
                    super::KbPumpEvent::Token("关于自行车 [1]".to_owned()),
                    super::KbPumpEvent::Finished {
                        usage: bicycle_protocol::openai::usage(10, 5),
                    },
                ]
                .into_iter()
                .collect(),
            })
        }
    }

    async fn mock_ctx() -> super::KbContext<MockHost> {
        let store = KbStore::open_in_memory().await.expect("open memory store");
        super::KbContext {
            config: super::KbServiceConfig {
                default_max_tokens: 1024,
                top_p: 0.9,
                top_k: 40,
                repeat_penalty: 1.1,
                ttft_timeout: Duration::from_secs(5),
                token_timeout: Duration::from_secs(5),
                auto_model: "auto".to_owned(),
            },
            kb: Arc::new(store),
            host: Arc::new(MockHost {
                lock: Arc::new(tokio::sync::Mutex::new(())),
            }),
        }
    }

    #[tokio::test]
    async fn query_retrieves_and_selects_citations() {
        let ctx = mock_ctx().await;
        let collection = super::create_collection(&ctx, "手册", "embed-model")
            .await
            .expect("create collection");
        super::add_document(&ctx, &collection.id, "a.md", "关于自行车的保养说明。")
            .await
            .expect("add document");

        // `"auto"` resolves via the host before model validation.
        let resp = super::query(
            &ctx,
            super::KbQueryRequest {
                model: "auto".to_owned(),
                collection_id: collection.id.clone(),
                query: "自行车".to_owned(),
                top_k: None,
                max_tokens: None,
                temperature: None,
                instructions: None,
            },
        )
        .await
        .expect("query succeeds");
        assert_eq!(resp.model, "chat-model");
        assert_eq!(resp.answer, "关于自行车 [1]");
        assert_eq!(resp.citations.len(), 1);
        assert_eq!(resp.citations[0].document_name, "a.md");

        // Unknown models are rejected before touching the store.
        let err = super::query(
            &ctx,
            super::KbQueryRequest {
                model: "missing-model".to_owned(),
                collection_id: collection.id,
                query: "自行车".to_owned(),
                top_k: None,
                max_tokens: None,
                temperature: None,
                instructions: None,
            },
        )
        .await
        .expect_err("missing model rejected");
        assert!(matches!(err, super::KbServiceError::ModelNotFound { .. }));
    }

    #[tokio::test]
    async fn create_collection_rejects_chat_or_missing_embedding_models() {
        let ctx = mock_ctx().await;
        for model in ["chat-model", "missing-model"] {
            let err = super::create_collection(&ctx, "手册", model)
                .await
                .expect_err("non-embedding model must be rejected");
            assert!(matches!(err, super::KbServiceError::ModelNotFound { .. }));
        }
        super::create_collection(&ctx, "手册", "embed-model")
            .await
            .expect("embedding model accepted");
    }

    #[tokio::test]
    async fn create_collection_auto_selects_host_default_embedding_model() {
        let ctx = mock_ctx().await;
        for input in ["", "auto"] {
            let c = super::create_collection(&ctx, "自动向量库", input)
                .await
                .expect("auto-selected default embedding model");
            assert_eq!(c.embedding_model, "embed-model");
        }
        // Explicit non-embedding model is still rejected (never silently swapped).
        let err = super::create_collection(&ctx, "错模型", "chat-model")
            .await
            .expect_err("explicit chat model rejected");
        assert!(matches!(err, super::KbServiceError::ModelNotFound { .. }));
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
