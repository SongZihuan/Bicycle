//! OpenAI-compatible wire types backed by `async-openai`'s SDK types.
//!
//! Requests and responses reuse `async-openai` structs directly.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use async_openai::error::ApiError;
pub use async_openai::types::chat::{
    ChatChoice, ChatChoiceStream, ChatCompletionMessageToolCall,
    ChatCompletionMessageToolCallChunk, ChatCompletionMessageToolCalls,
    ChatCompletionNamedToolChoice, ChatCompletionRequestMessage, ChatCompletionResponseMessage,
    ChatCompletionStreamOptions, ChatCompletionStreamResponseDelta, ChatCompletionTool,
    ChatCompletionToolChoiceOption, ChatCompletionTools, Choice, CompletionFinishReason,
    CompletionUsage, CreateChatCompletionRequest, CreateChatCompletionResponse,
    CreateChatCompletionStreamResponse, FinishReason, FunctionCall, FunctionCallStream,
    FunctionObject, FunctionType, Prompt, ResponseFormat, ResponseFormatJsonSchema, Role,
    StopConfiguration, ToolChoiceOptions,
};
pub use async_openai::types::completions::{CreateCompletionRequest, CreateCompletionResponse};
pub use async_openai::types::embeddings::{
    Base64Embedding, Base64EmbeddingVector, CreateBase64EmbeddingResponse, CreateEmbeddingRequest,
    CreateEmbeddingResponse, Embedding, EmbeddingInput, EmbeddingUsage, EncodingFormat,
};
pub use async_openai::types::models::{ListModelResponse, Model};
pub use async_openai::types::responses::{
    AssistantRole, CreateConversationItemsRequest, CreateConversationRequest,
    DeleteConversationResponse, InputItem, Message as ConversationItemMessage,
    MessageContent as ConversationMessageContent, MessageRole as ConversationMessageRole,
    MessageStatus as ConversationMessageStatus, OutputTextContent, UpdateConversationRequest,
};
pub use async_openai::types::responses::{
    ConversationItem, ConversationItemList, ConversationResource,
};

pub const OBJECT_CHAT_COMPLETION: &str = "chat.completion";
pub const OBJECT_CHAT_COMPLETION_CHUNK: &str = "chat.completion.chunk";
pub const OBJECT_TEXT_COMPLETION: &str = "text_completion";
pub const OBJECT_LIST: &str = "list";
pub const OBJECT_EMBEDDING: &str = "embedding";
pub const OBJECT_MODEL: &str = "model";
pub const OBJECT_CONVERSATION: &str = "conversation";
pub const OBJECT_CONVERSATION_DELETED: &str = "conversation.deleted";
pub const SSE_DONE: &str = "[DONE]";

pub type Usage = CompletionUsage;
pub type StreamOptions = ChatCompletionStreamOptions;
pub type Stop = StopConfiguration;
pub type AssistantMessage = ChatCompletionResponseMessage;
pub type ToolCall = ChatCompletionMessageToolCalls;
pub type ChatCompletionChunk = CreateChatCompletionStreamResponse;
pub type ChunkChoice = ChatChoiceStream;
pub type Delta = ChatCompletionStreamResponseDelta;
pub type ModelList = ListModelResponse;
pub type EmbeddingsRequest = CreateEmbeddingRequest;
pub type EmbeddingsUsage = EmbeddingUsage;
pub type Conversation = ConversationResource;
pub type ConversationDeleted = DeleteConversationResponse;
pub type ItemList = ConversationItemList;
pub type ItemCreateRequest = CreateConversationItemsRequest;
pub type ConversationCreateRequest = CreateConversationRequest;
pub type ConversationUpdateRequest = UpdateConversationRequest;
pub type ErrorBody = ApiError;
pub type CompletionResponse = CreateCompletionResponse;
pub type CompletionChunk = CreateCompletionResponse;
pub type CompletionChoice = Choice;

/// Wire name of a [`Role`] (`system`, `user`, ...).
pub const fn role_name(role: Role) -> &'static str {
    match role {
        Role::Developer => "developer",
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::Function => "function",
    }
}

/// Wire name of a [`FinishReason`].
pub const fn finish_reason_name(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::FunctionCall => "function_call",
    }
}

/// Legacy completions only allow a subset of chat finish reasons.
pub fn completion_finish_reason(reason: FinishReason) -> CompletionFinishReason {
    match reason {
        FinishReason::Length => CompletionFinishReason::Length,
        FinishReason::ContentFilter => CompletionFinishReason::ContentFilter,
        _ => CompletionFinishReason::Stop,
    }
}

/// Token usage for a completion.
pub fn usage(prompt_tokens: u32, completion_tokens: u32) -> Usage {
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens + completion_tokens,
        ..Default::default()
    }
}

// ============================================================================
// Stop sequences
// ============================================================================

fn stop_sequences(stop: &Stop) -> &[String] {
    match stop {
        StopConfiguration::String(text) => std::slice::from_ref(text),
        StopConfiguration::StringArray(texts) => texts.as_slice(),
    }
}

/// Offset in `text` where the earliest stop sequence starts.
pub fn stop_find(stop: &Stop, text: &str) -> Option<usize> {
    stop_sequences(stop)
        .iter()
        .filter_map(|seq| text.find(seq.as_str()))
        .min()
}

/// The stop sequence matched earliest in `text`.
pub fn stop_matched(stop: &Stop, text: &str) -> Option<String> {
    stop_sequences(stop)
        .iter()
        .filter_map(|seq| text.find(seq.as_str()).map(|index| (index, seq)))
        .min_by_key(|(index, _)| *index)
        .map(|(_, seq)| seq.clone())
}

/// Longest stop sequence length (used to hold back a partial match tail).
pub fn stop_max_len(stop: &Stop) -> usize {
    stop_sequences(stop)
        .iter()
        .map(|seq| seq.len())
        .max()
        .unwrap_or(0)
}

// ============================================================================
// Prompt / embedding input helpers
// ============================================================================

/// The single prompt string; `None` when the client sent a batch or tokens.
pub fn prompt_single(prompt: &Prompt) -> Option<&str> {
    match prompt {
        Prompt::String(text) => Some(text.as_str()),
        Prompt::StringArray(texts) if texts.len() == 1 => texts.first().map(String::as_str),
        _ => None,
    }
}

/// Whether the prompt carries raw token ids rather than text.
pub fn prompt_is_tokens(prompt: &Prompt) -> bool {
    matches!(
        prompt,
        Prompt::IntegerArray(_) | Prompt::ArrayOfIntegerArray(_)
    )
}

/// Input texts, in request order; `None` for empty strings, empty batches or token ids.
pub fn embedding_texts(input: &EmbeddingInput) -> Option<Vec<String>> {
    match input {
        EmbeddingInput::String(text) if !text.is_empty() => Some(vec![text.clone()]),
        EmbeddingInput::StringArray(texts)
            if !texts.is_empty() && texts.iter().all(|t| !t.is_empty()) =>
        {
            Some(texts.clone())
        }
        _ => None,
    }
}

/// Whether the embedding input carries raw token ids.
pub fn embedding_is_tokens(input: &EmbeddingInput) -> bool {
    matches!(
        input,
        EmbeddingInput::IntegerArray(_) | EmbeddingInput::ArrayOfIntegerArray(_)
    )
}

/// Whether the client asked for base64-encoded embedding vectors.
pub fn wants_base64(req: &CreateEmbeddingRequest) -> bool {
    req.encoding_format == Some(EncodingFormat::Base64)
}

/// Encode an embedding vector as OpenAI's little-endian float32 base64 string.
pub fn encode_base64(vector: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// ============================================================================
// Request helpers on upstream SDK types
// ============================================================================

pub fn chat_is_streaming(req: &CreateChatCompletionRequest) -> bool {
    req.stream.unwrap_or(false)
}

/// Newer clients send `max_completion_tokens`; older ones `max_tokens`.
pub fn chat_max_output_tokens(req: &CreateChatCompletionRequest) -> Option<u32> {
    #[allow(deprecated)]
    let legacy = req.max_tokens;
    req.max_completion_tokens.or(legacy)
}

pub fn chat_include_usage(req: &CreateChatCompletionRequest) -> bool {
    req.stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false)
}

#[allow(deprecated)]
pub fn chat_seed(req: &CreateChatCompletionRequest) -> Option<i64> {
    req.seed
}

pub fn completion_is_streaming(req: &CreateCompletionRequest) -> bool {
    req.stream.unwrap_or(false)
}

pub fn completion_include_usage(req: &CreateCompletionRequest) -> bool {
    req.stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false)
}

// ============================================================================
// Responses and chunks (direct SDK structs + constructors)
// ============================================================================

pub fn chat_completion_response(
    id: &str,
    model: &str,
    created: u64,
) -> CreateChatCompletionResponse {
    CreateChatCompletionResponse {
        id: id.to_owned(),
        choices: Vec::new(),
        created: created as u32,
        model: model.to_owned(),
        object: OBJECT_CHAT_COMPLETION.to_owned(),
        usage: None,
        ..Default::default()
    }
}

pub fn assistant_message(
    content: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
) -> AssistantMessage {
    #[allow(deprecated)]
    AssistantMessage {
        role: Role::Assistant,
        content,
        tool_calls,
        ..Default::default()
    }
}

pub fn chat_chunk(id: &str, model: &str, created: u64) -> ChatCompletionChunk {
    #[allow(deprecated)]
    ChatCompletionChunk {
        id: id.to_owned(),
        choices: Vec::new(),
        created: created as u32,
        model: model.to_owned(),
        object: OBJECT_CHAT_COMPLETION_CHUNK.to_owned(),
        ..Default::default()
    }
}

pub fn role_chunk(id: &str, model: &str, created: u64) -> ChatCompletionChunk {
    let mut chunk = chat_chunk(id, model, created);
    chunk.choices.push(ChunkChoice {
        index: 0,
        delta: Delta {
            role: Some(Role::Assistant),
            ..Default::default()
        },
        finish_reason: None,
        logprobs: None,
    });
    chunk
}

pub fn content_chunk(
    id: &str,
    model: &str,
    created: u64,
    text: impl Into<String>,
) -> ChatCompletionChunk {
    let mut chunk = chat_chunk(id, model, created);
    chunk.choices.push(ChunkChoice {
        index: 0,
        delta: Delta {
            content: Some(text.into()),
            ..Default::default()
        },
        finish_reason: None,
        logprobs: None,
    });
    chunk
}

pub fn tool_calls_chunk(
    id: &str,
    model: &str,
    created: u64,
    calls: &[ToolCall],
) -> ChatCompletionChunk {
    let tool_calls: Vec<ChatCompletionMessageToolCallChunk> = calls
        .iter()
        .enumerate()
        .filter_map(|(index, call)| match call {
            ChatCompletionMessageToolCalls::Function(call) => {
                Some(ChatCompletionMessageToolCallChunk {
                    index: index as u32,
                    id: Some(call.id.clone()),
                    r#type: Some(FunctionType::Function),
                    function: Some(FunctionCallStream {
                        name: Some(call.function.name.clone()),
                        arguments: Some(call.function.arguments.clone()),
                    }),
                })
            }
            _ => None,
        })
        .collect();
    let mut chunk = chat_chunk(id, model, created);
    chunk.choices.push(ChunkChoice {
        index: 0,
        delta: Delta {
            tool_calls: Some(tool_calls),
            ..Default::default()
        },
        finish_reason: None,
        logprobs: None,
    });
    chunk
}

pub fn finish_chunk(
    id: &str,
    model: &str,
    created: u64,
    finish: FinishReason,
) -> ChatCompletionChunk {
    let mut chunk = chat_chunk(id, model, created);
    chunk.choices.push(ChunkChoice {
        index: 0,
        delta: Delta::default(),
        finish_reason: Some(finish),
        logprobs: None,
    });
    chunk
}

pub fn usage_chunk(id: &str, model: &str, created: u64, usage: Usage) -> ChatCompletionChunk {
    let mut chunk = chat_chunk(id, model, created);
    chunk.usage = Some(usage);
    chunk
}

pub fn completion_response(id: &str, model: &str, created: u64) -> CompletionResponse {
    CreateCompletionResponse {
        id: id.to_owned(),
        object: OBJECT_TEXT_COMPLETION.to_owned(),
        created: created as u32,
        model: model.to_owned(),
        choices: Vec::new(),
        usage: None,
        system_fingerprint: None,
    }
}

pub fn completion_choice(text: String, index: u32, finish: Option<FinishReason>) -> Choice {
    Choice {
        text,
        index,
        logprobs: None,
        finish_reason: finish.map(completion_finish_reason),
    }
}

pub fn completion_chunk_text(
    id: &str,
    model: &str,
    created: u64,
    text: impl Into<String>,
) -> CompletionResponse {
    let mut chunk = completion_response(id, model, created);
    chunk.choices.push(completion_choice(text.into(), 0, None));
    chunk
}

pub fn completion_chunk_finish(
    id: &str,
    model: &str,
    created: u64,
    finish: FinishReason,
) -> CompletionResponse {
    let mut chunk = completion_response(id, model, created);
    chunk
        .choices
        .push(completion_choice(String::new(), 0, Some(finish)));
    chunk
}

pub fn completion_chunk_usage(
    id: &str,
    model: &str,
    created: u64,
    usage: Usage,
) -> CompletionResponse {
    let mut chunk = completion_response(id, model, created);
    chunk.usage = Some(usage);
    chunk
}

// ============================================================================
// Request message text extraction
// ============================================================================

/// Role of a chat request message.
pub fn message_role(message: &ChatCompletionRequestMessage) -> Role {
    match message {
        ChatCompletionRequestMessage::Developer(_) => Role::Developer,
        ChatCompletionRequestMessage::System(_) => Role::System,
        ChatCompletionRequestMessage::User(_) => Role::User,
        ChatCompletionRequestMessage::Assistant(_) => Role::Assistant,
        ChatCompletionRequestMessage::Tool(_) => Role::Tool,
        ChatCompletionRequestMessage::Function(_) => Role::Function,
    }
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Flattened text of a chat request message (image parts are ignored).
pub fn message_text(message: &ChatCompletionRequestMessage) -> String {
    let value = serde_json::to_value(message).unwrap_or(Value::Null);
    content_text(&value["content"])
}

// ============================================================================
// Models
// ============================================================================

pub fn model(id: impl Into<String>, owned_by: impl Into<String>, created: u64) -> Model {
    Model {
        id: id.into(),
        object: OBJECT_MODEL.to_owned(),
        created: created as u32,
        owned_by: owned_by.into(),
        shutdown_date: None,
    }
}

pub fn model_list(data: Vec<Model>) -> ModelList {
    ModelList {
        object: OBJECT_LIST.to_owned(),
        data,
    }
}

// ============================================================================
// Embeddings response construction
// ============================================================================

fn embedding_usage(prompt_tokens: u32) -> EmbeddingUsage {
    EmbeddingUsage {
        prompt_tokens,
        total_tokens: prompt_tokens,
    }
}

pub fn float_embeddings_response(
    model_name: &str,
    vectors: Vec<Vec<f32>>,
    prompt_tokens: u32,
) -> CreateEmbeddingResponse {
    let data = vectors
        .into_iter()
        .enumerate()
        .map(|(index, vector)| Embedding {
            index: index as u32,
            object: OBJECT_EMBEDDING.to_owned(),
            embedding: vector,
        })
        .collect();
    CreateEmbeddingResponse {
        object: OBJECT_LIST.to_owned(),
        model: model_name.to_owned(),
        data,
        usage: embedding_usage(prompt_tokens),
    }
}

pub fn base64_embeddings_response(
    model_name: &str,
    vectors: Vec<Vec<f32>>,
    prompt_tokens: u32,
) -> CreateBase64EmbeddingResponse {
    let data = vectors
        .into_iter()
        .enumerate()
        .map(|(index, vector)| Base64Embedding {
            index: index as u32,
            object: OBJECT_EMBEDDING.to_owned(),
            embedding: Base64EmbeddingVector(encode_base64(&vector)),
        })
        .collect();
    CreateBase64EmbeddingResponse {
        object: OBJECT_LIST.to_owned(),
        model: model_name.to_owned(),
        data,
        usage: embedding_usage(prompt_tokens),
    }
}

/// Error envelope OpenAI clients expect (`{"error": {...}}`).
///
/// `async-openai` provides the inner [`ApiError`] type but no standalone HTTP
/// envelope struct without its client runtime feature.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ApiError,
}

impl ErrorResponse {
    pub fn new(
        kind: impl Into<String>,
        message: impl Into<String>,
        param: Option<&str>,
        code: Option<&str>,
    ) -> Self {
        Self {
            error: ApiError {
                message: message.into(),
                r#type: Some(kind.into()),
                param: param.map(str::to_owned),
                code: code.map(str::to_owned),
                misalignment: None,
            },
        }
    }
}

// ============================================================================
// Conversations
// ============================================================================

pub fn conversation(id: &str, created_at: u64, metadata: Value) -> Conversation {
    ConversationResource {
        id: id.to_owned(),
        object: OBJECT_CONVERSATION.to_owned(),
        metadata: metadata.into(),
        created_at,
    }
}

/// List of conversations (`async-openai` only defines conversation item lists).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationList {
    pub object: String,
    pub data: Vec<Conversation>,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
    pub has_more: bool,
}

impl ConversationList {
    pub fn new(data: Vec<Conversation>, has_more: bool) -> Self {
        let first_id = data.first().map(|c| c.id.clone());
        let last_id = data.last().map(|c| c.id.clone());
        Self {
            object: OBJECT_LIST.to_owned(),
            data,
            first_id,
            last_id,
            has_more,
        }
    }
}

/// Convert the SDK transparent [`async_openai::types::Metadata`] wrapper to a `Value`.
pub fn metadata_value(metadata: &async_openai::types::Metadata) -> Value {
    serde_json::to_value(metadata).unwrap_or(Value::Null)
}

pub fn conversation_deleted(id: &str) -> ConversationDeleted {
    DeleteConversationResponse {
        id: id.to_owned(),
        object: OBJECT_CONVERSATION_DELETED.to_owned(),
        deleted: true,
    }
}

/// Extract `(type, role, text)` from a conversation [`InputItem`].
pub fn input_item_parts(item: &InputItem) -> (String, Option<String>, String) {
    let value = serde_json::to_value(item).unwrap_or(Value::Null);
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message")
        .to_owned();
    let role = value.get("role").and_then(Value::as_str).map(str::to_owned);
    let text = value.get("content").map(content_text).unwrap_or_default();
    (kind, role, text)
}

/// Build a stored conversation message item as the SDK `ConversationItem`.
pub fn conversation_message_item(
    id: impl Into<String>,
    role: &str,
    text: impl Into<String>,
    status: &str,
) -> ConversationItem {
    use async_openai::types::responses::{
        InputTextContent, MessageContent, MessageRole, MessageStatus, OutputTextContent,
    };
    let role_enum = match role {
        "assistant" => MessageRole::Assistant,
        "system" => MessageRole::System,
        "developer" => MessageRole::Developer,
        "tool" => MessageRole::Tool,
        _ => MessageRole::User,
    };
    let status_enum = match status {
        "completed" => MessageStatus::Completed,
        "in_progress" => MessageStatus::InProgress,
        _ => MessageStatus::Incomplete,
    };
    let content = if role == "assistant" {
        MessageContent::OutputText(OutputTextContent {
            text: text.into(),
            annotations: Vec::new(),
            logprobs: None,
        })
    } else {
        MessageContent::InputText(InputTextContent {
            text: text.into(),
            prompt_cache_breakpoint: None,
        })
    };
    ConversationItem::Message(ConversationItemMessage {
        id: id.into(),
        status: status_enum,
        role: role_enum,
        content: vec![content],
        phase: None,
    })
}

pub fn item_list(data: Vec<ConversationItem>, has_more: bool) -> ItemList {
    let first_id = data.first().and_then(|item| match item {
        ConversationItem::Message(m) => Some(m.id.clone()),
        _ => None,
    });
    let last_id = data.last().and_then(|item| match item {
        ConversationItem::Message(m) => Some(m.id.clone()),
        _ => None,
    });
    ItemList {
        object: OBJECT_LIST.to_owned(),
        data,
        has_more,
        first_id,
        last_id,
    }
}
