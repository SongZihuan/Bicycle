//! Minimal OpenAI-compatible HTTP types.
//!
//! Only the subset Bicycle serves is modeled. Requests are parsed
//! permissively (serde ignores unknown fields by default), responses are
//! serialized exactly as clients expect.

use base64::Engine as _;
use serde::{Deserialize, Serialize};

pub const OBJECT_CHAT_COMPLETION: &str = "chat.completion";
pub const OBJECT_CHAT_COMPLETION_CHUNK: &str = "chat.completion.chunk";
pub const OBJECT_LIST: &str = "list";
pub const OBJECT_EMBEDDING: &str = "embedding";
pub const OBJECT_MODEL: &str = "model";

// ============================================================================
// Messages
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
    Function,
}

impl Role {
    /// Wire name used in the worker protocol (`system`, `user`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Developer => "developer",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::Function => "function",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl MessageContent {
    /// Flatten text parts; image parts are dropped (unsupported in V1).
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: Some(MessageContent::Text(text.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: Some(MessageContent::Text(text.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    /// Message text, empty when the message carries no content.
    pub fn text(&self) -> String {
        self.content
            .as_ref()
            .map(MessageContent::text)
            .unwrap_or_default()
    }
}

// ============================================================================
// Request
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Stop {
    One(String),
    Many(Vec<String>),
}

impl Stop {
    pub fn matches(&self, text: &str) -> bool {
        match self {
            Self::One(seq) => text.contains(seq),
            Self::Many(seqs) => seqs.iter().any(|seq| text.contains(seq)),
        }
    }

    fn sequences(&self) -> &[String] {
        match self {
            Self::One(seq) => std::slice::from_ref(seq),
            Self::Many(seqs) => seqs,
        }
    }

    /// Longest stop sequence, in bytes.
    pub fn max_len(&self) -> usize {
        self.sequences().iter().map(String::len).max().unwrap_or(0)
    }

    /// Earliest byte index of any stop sequence in `text`.
    pub fn find(&self, text: &str) -> Option<usize> {
        self.sequences()
            .iter()
            .filter_map(|seq| text.find(seq))
            .min()
    }

    /// The stop sequence that occurs earliest in `text`, if any.
    pub fn matched(&self, text: &str) -> Option<String> {
        self.sequences()
            .iter()
            .filter(|seq| text.contains(*seq))
            .min_by_key(|seq| text.find(*seq).unwrap_or(usize::MAX))
            .cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StreamOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_usage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_obfuscation: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Bicycle extension: the chat session this request belongs to. When set,
    /// the router persists the turn to the session history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// OpenAI Conversations id; same meaning as `session_id`. `session_id`
    /// wins when both are sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// llama.cpp-style extension: nucleus cutoff size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// llama.cpp-style extension: repetition penalty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_penalty: Option<f32>,
    /// Tools offered by the client, OpenAI shape. The router constrains the
    /// model to a JSON envelope and converts it to `tool_calls`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
    /// Deprecated Bicycle extension kept for wire compatibility. The router
    /// no longer executes tools; the standalone `bicycle-llm` agent owns the
    /// tool loop and the router always returns `tool_calls` to the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_execute_tools: Option<bool>,
}

impl ChatCompletionRequest {
    pub fn is_streaming(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    /// Newer clients send `max_completion_tokens`; older ones `max_tokens`.
    pub fn max_output_tokens(&self) -> Option<u32> {
        self.max_completion_tokens.or(self.max_tokens)
    }

    pub fn include_usage(&self) -> bool {
        self.stream_options
            .as_ref()
            .and_then(|o| o.include_usage)
            .unwrap_or(false)
    }
}

// ============================================================================
// Response
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

impl Usage {
    pub fn new(prompt_tokens: u32, completion_tokens: u32) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

impl FinishReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
            Self::ContentFilter => "content_filter",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

impl AssistantMessage {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: Some(text.into()),
            tool_calls: None,
            refusal: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatChoice {
    pub index: u32,
    pub message: AssistantMessage,
    pub finish_reason: Option<FinishReason>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatCompletionResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_fingerprint: Option<String>,
}

impl ChatCompletionResponse {
    pub fn new(id: impl Into<String>, model: impl Into<String>, created: u64) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_CHAT_COMPLETION.into(),
            created,
            model: model.into(),
            choices: Vec::new(),
            usage: None,
            system_fingerprint: None,
        }
    }
}

// ============================================================================
// Streaming chunks
// ============================================================================

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Delta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkChoice {
    pub index: u32,
    pub delta: Delta,
    pub finish_reason: Option<FinishReason>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ChatCompletionChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChunkChoice>,
    #[serde(default)]
    pub usage: Option<Usage>,
    /// When `stream_options.include_usage` is set, every chunk carries a
    /// `usage` field (`null` until the final usage-only chunk).
    #[serde(skip)]
    pub include_usage: bool,
}

impl Serialize for ChatCompletionChunk {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;

        let mut state = serializer.serialize_struct("ChatCompletionChunk", 7)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("object", &self.object)?;
        state.serialize_field("created", &self.created)?;
        state.serialize_field("model", &self.model)?;
        state.serialize_field("choices", &self.choices)?;
        if self.include_usage {
            state.serialize_field("usage", &self.usage)?;
        }
        state.end()
    }
}

impl ChatCompletionChunk {
    pub fn new(id: impl Into<String>, model: impl Into<String>, created: u64) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_CHAT_COMPLETION_CHUNK.into(),
            created,
            model: model.into(),
            choices: Vec::new(),
            usage: None,
            include_usage: false,
        }
    }

    pub fn with_include_usage(mut self, include_usage: bool) -> Self {
        self.include_usage = include_usage;
        self
    }

    /// One content delta for choice 0.
    pub fn content(
        id: impl Into<String>,
        model: impl Into<String>,
        created: u64,
        text: impl Into<String>,
    ) -> Self {
        let mut chunk = Self::new(id, model, created);
        chunk.choices.push(ChunkChoice {
            index: 0,
            delta: Delta {
                content: Some(text.into()),
                ..Delta::default()
            },
            finish_reason: None,
        });
        chunk
    }

    /// Final choice chunk carrying the finish reason.
    pub fn finish(
        id: impl Into<String>,
        model: impl Into<String>,
        created: u64,
        reason: FinishReason,
    ) -> Self {
        let mut chunk = Self::new(id, model, created);
        chunk.choices.push(ChunkChoice {
            index: 0,
            delta: Delta::default(),
            finish_reason: Some(reason),
        });
        chunk
    }

    /// Usage-only chunk (sent after the finish chunk when `include_usage` is set).
    pub fn usage(
        id: impl Into<String>,
        model: impl Into<String>,
        created: u64,
        usage: Usage,
    ) -> Self {
        let mut chunk = Self::new(id, model, created);
        chunk.usage = Some(usage);
        chunk.include_usage = true;
        chunk
    }
}

/// SSE terminator sent after the last chunk.
pub const SSE_DONE: &str = "[DONE]";

// ============================================================================
// Models
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub owned_by: String,
}

impl Model {
    pub fn new(id: impl Into<String>, owned_by: impl Into<String>, created: u64) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_MODEL.into(),
            created,
            owned_by: owned_by.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelList {
    pub object: String,
    pub data: Vec<Model>,
}

impl ModelList {
    pub fn new(data: Vec<Model>) -> Self {
        Self {
            object: OBJECT_LIST.into(),
            data,
        }
    }
}

// ============================================================================
// Conversations
// ============================================================================
//
// The Conversations API is how sessions are exposed on the OpenAI-compatible
// surface: `/v1/conversations` maps onto the router's durable chat history.

pub const OBJECT_CONVERSATION: &str = "conversation";
pub const OBJECT_CONVERSATION_DELETED: &str = "conversation.deleted";
pub const OBJECT_CONVERSATION_ITEM: &str = "conversation.item";

/// One conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub object: String,
    pub created_at: u64,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

impl Conversation {
    pub fn new(id: impl Into<String>, created_at: u64, metadata: serde_json::Value) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_CONVERSATION.into(),
            created_at,
            metadata,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationList {
    pub object: String,
    pub data: Vec<Conversation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_id: Option<String>,
    pub has_more: bool,
}

impl ConversationList {
    pub fn new(data: Vec<Conversation>, has_more: bool) -> Self {
        let first_id = data.first().map(|c| c.id.clone());
        let last_id = data.last().map(|c| c.id.clone());
        Self {
            object: OBJECT_LIST.into(),
            data,
            first_id,
            last_id,
            has_more,
        }
    }
}

/// `POST /v1/conversations`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ConversationCreateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<ConversationItemInput>>,
    /// Bicycle extension: model bound to the conversation. Chat completions
    /// may still override it per request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// `POST /v1/conversations/{id}` (`PATCH` is accepted as well).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ConversationUpdateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationDeleted {
    pub id: String,
    pub object: String,
    pub deleted: bool,
}

impl ConversationDeleted {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_CONVERSATION_DELETED.into(),
            deleted: true,
        }
    }
}

/// One content part of a conversation item. Kept permissive so clients can
/// send `input_text`, `output_text`, `text`, `input_image`, ... unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemContent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ItemContent {
    pub fn text(kind: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            text: Some(text.into()),
            extra: serde_json::Map::new(),
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        self.text.as_deref()
    }
}

/// `content` of an item sent by a client: a plain string or content parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ItemContentInput {
    Text(String),
    Parts(Vec<ItemContent>),
}

impl ItemContentInput {
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|part| part.as_text())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// Item sent to `POST /v1/conversations/{id}/items`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationItemInput {
    #[serde(rename = "type", default = "message_item_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ItemContentInput>,
}

fn message_item_kind() -> String {
    "message".into()
}

impl ConversationItemInput {
    pub fn message(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            kind: "message".into(),
            role: Some(role.into()),
            content: Some(ItemContentInput::Text(content.into())),
        }
    }

    pub fn text(&self) -> String {
        self.content
            .as_ref()
            .map(ItemContentInput::text)
            .unwrap_or_default()
    }
}

/// `POST /v1/conversations/{id}/items`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ItemCreateRequest {
    #[serde(default)]
    pub items: Vec<ConversationItemInput>,
}

/// One item as stored/returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationItem {
    pub id: String,
    pub object: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Vec<ItemContent>,
    pub created_at: u64,
}

impl ConversationItem {
    pub fn message(
        id: impl Into<String>,
        role: &str,
        text: impl Into<String>,
        created_at: u64,
    ) -> Self {
        let kind = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        Self {
            id: id.into(),
            object: OBJECT_CONVERSATION_ITEM.into(),
            kind: "message".into(),
            status: "completed".into(),
            role: Some(role.into()),
            content: vec![ItemContent::text(kind, text)],
            created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemList {
    pub object: String,
    pub data: Vec<ConversationItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_id: Option<String>,
    pub has_more: bool,
}

impl ItemList {
    pub fn new(data: Vec<ConversationItem>, has_more: bool) -> Self {
        let first_id = data.first().map(|i| i.id.clone());
        let last_id = data.last().map(|i| i.id.clone());
        Self {
            object: OBJECT_LIST.into(),
            data,
            first_id,
            last_id,
            has_more,
        }
    }
}

// ============================================================================
// Legacy text completions
// ============================================================================
//
// The pre-chat `POST /v1/completions` surface. Bicycle serves it through the
// chat pipeline: the prompt is wrapped as a single user message and goes
// through the model's chat template (documented; true raw completion is not
// expressible in the worker protocol).

pub const OBJECT_TEXT_COMPLETION: &str = "text_completion";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Prompt {
    One(String),
    Many(Vec<String>),
    Tokens(Vec<u32>),
    TokenBatches(Vec<Vec<u32>>),
}

impl Prompt {
    /// The single prompt string; `None` when the client sent a batch or tokens.
    pub fn single(&self) -> Option<&str> {
        match self {
            Self::One(text) => Some(text),
            Self::Many(texts) if texts.len() == 1 => texts.first().map(String::as_str),
            _ => None,
        }
    }

    /// Raw token IDs, which the tokenizer-less router cannot detokenize.
    pub fn is_tokens(&self) -> bool {
        matches!(self, Self::Tokens(_) | Self::TokenBatches(_))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionsRequest {
    pub model: String,
    pub prompt: Prompt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logit_bias: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_of: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logprobs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Bicycle extension: the chat session this request belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl CompletionsRequest {
    pub fn is_streaming(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    pub fn include_usage(&self) -> bool {
        self.stream_options
            .as_ref()
            .and_then(|o| o.include_usage)
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionChoice {
    pub text: String,
    pub index: u32,
    pub finish_reason: Option<FinishReason>,
    pub logprobs: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<CompletionChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_fingerprint: Option<String>,
}

impl CompletionResponse {
    pub fn new(id: impl Into<String>, model: impl Into<String>, created: u64) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_TEXT_COMPLETION.into(),
            created,
            model: model.into(),
            choices: Vec::new(),
            usage: None,
            system_fingerprint: None,
        }
    }
}

/// Legacy streaming chunk: same shape, `finish_reason` set on the last one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CompletionChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<CompletionChoice>,
    #[serde(default)]
    pub usage: Option<Usage>,
    /// When `stream_options.include_usage` is set, every chunk carries a
    /// `usage` field (`null` until the final usage-only chunk).
    #[serde(skip)]
    pub include_usage: bool,
}

impl Serialize for CompletionChunk {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;

        let mut state = serializer.serialize_struct("CompletionChunk", 7)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("object", &self.object)?;
        state.serialize_field("created", &self.created)?;
        state.serialize_field("model", &self.model)?;
        state.serialize_field("choices", &self.choices)?;
        if self.include_usage {
            state.serialize_field("usage", &self.usage)?;
        }
        state.end()
    }
}

impl CompletionChunk {
    pub fn new(id: impl Into<String>, model: impl Into<String>, created: u64) -> Self {
        Self {
            id: id.into(),
            object: OBJECT_TEXT_COMPLETION.into(),
            created,
            model: model.into(),
            choices: Vec::new(),
            usage: None,
            include_usage: false,
        }
    }

    pub fn with_include_usage(mut self, include_usage: bool) -> Self {
        self.include_usage = include_usage;
        self
    }

    pub fn text(
        id: impl Into<String>,
        model: impl Into<String>,
        created: u64,
        text: impl Into<String>,
    ) -> Self {
        let mut chunk = Self::new(id, model, created);
        chunk.choices.push(CompletionChoice {
            index: 0,
            text: text.into(),
            finish_reason: None,
            logprobs: None,
        });
        chunk
    }

    pub fn finish(
        id: impl Into<String>,
        model: impl Into<String>,
        created: u64,
        reason: FinishReason,
    ) -> Self {
        let mut chunk = Self::new(id, model, created);
        chunk.choices.push(CompletionChoice {
            index: 0,
            text: String::new(),
            finish_reason: Some(reason),
            logprobs: None,
        });
        chunk
    }

    /// Usage-only chunk sent after the finish chunk when `include_usage` is set.
    pub fn usage(
        id: impl Into<String>,
        model: impl Into<String>,
        created: u64,
        usage: Usage,
    ) -> Self {
        let mut chunk = Self::new(id, model, created);
        chunk.usage = Some(usage);
        chunk.include_usage = true;
        chunk
    }
}

// ============================================================================
// Embeddings
//
// `POST /v1/embeddings`. OpenAI shape: a list of embedding objects plus
// token usage. `encoding_format: "base64"` returns each vector as base64 of
// its little-endian `f32` bytes, matching the OpenAI wire format.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncodingFormat {
    #[default]
    Float,
    Base64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingsRequest {
    pub model: String,
    pub input: Prompt,
    /// `"float"` (default) or `"base64"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding_format: Option<EncodingFormat>,
    /// OpenAI accepts this to truncate/zero-pad dimensions; Bicycle treats
    /// it as an upper bound and truncates longer vectors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

impl EmbeddingsRequest {
    pub fn wants_base64(&self) -> bool {
        self.encoding_format == Some(EncodingFormat::Base64)
    }

    /// Input texts, in request order. Empty batches, empty strings and raw
    /// token IDs are caller errors and surface as `None`.
    pub fn texts(&self) -> Option<Vec<String>> {
        match &self.input {
            Prompt::One(text) if !text.is_empty() => Some(vec![text.clone()]),
            Prompt::Many(texts) if !texts.is_empty() && texts.iter().all(|t| !t.is_empty()) => {
                Some(texts.clone())
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EmbeddingValue {
    Floats(Vec<f32>),
    Base64(String),
}

impl EmbeddingValue {
    pub fn from_vector(vector: Vec<f32>, as_base64: bool) -> Self {
        if as_base64 {
            let mut bytes = Vec::with_capacity(vector.len() * 4);
            for value in &vector {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            Self::Base64(base64::engine::general_purpose::STANDARD.encode(bytes))
        } else {
            Self::Floats(vector)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingObject {
    pub object: String,
    pub index: u32,
    pub embedding: EmbeddingValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingsUsage {
    pub prompt_tokens: u32,
    pub total_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingsResponse {
    pub object: String,
    pub data: Vec<EmbeddingObject>,
    pub model: String,
    pub usage: EmbeddingsUsage,
}

// ============================================================================
// Errors
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

impl ErrorResponse {
    pub fn new(
        kind: impl Into<String>,
        message: impl Into<String>,
        param: Option<&str>,
        code: Option<&str>,
    ) -> Self {
        Self {
            error: ErrorBody {
                message: message.into(),
                kind: kind.into(),
                param: param.map(str::to_owned),
                code: code.map(str::to_owned),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use serde_json::json;

    #[test]
    fn parses_realistic_request_and_ignores_unknown_fields() {
        let raw = json!({
            "model": "qwen2.5-7b-instruct-q4_k_m",
            "messages": [
                { "role": "system", "content": "You are helpful." },
                { "role": "user", "content": [{ "type": "text", "text": "你好" }] }
            ],
            "stream": true,
            "stream_options": { "include_usage": true },
            "max_tokens": 256,
            "temperature": 0.2,
            "tools": [{ "type": "function", "function": { "name": "x" } }],
            "response_format": { "type": "json_object" },
            "unknown_future_field": 1
        });

        let req: ChatCompletionRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.model, "qwen2.5-7b-instruct-q4_k_m");
        assert_eq!(req.messages.len(), 2);
        assert_eq!(req.messages[1].text(), "你好");
        assert!(req.is_streaming());
        assert_eq!(req.max_output_tokens(), Some(256));
        assert!(req.include_usage());
    }

    #[test]
    fn max_completion_tokens_wins_over_max_tokens() {
        let req: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "m",
            "messages": [],
            "max_tokens": 10,
            "max_completion_tokens": 20
        }))
        .unwrap();
        assert_eq!(req.max_output_tokens(), Some(20));
    }

    #[test]
    fn stop_sequences() {
        let one: Stop = serde_json::from_value(json!("\n\n")).unwrap();
        assert!(one.matches("a\n\nb"));
        let many: Stop = serde_json::from_value(json!(["END", "STOP"])).unwrap();
        assert!(many.matches("xSTOPy"));
        assert!(!many.matches("plain"));
    }

    #[test]
    fn response_serializes_like_openai() {
        let mut resp = ChatCompletionResponse::new("chatcmpl-1", "qwen", 1_700_000_000);
        resp.choices.push(ChatChoice {
            index: 0,
            message: AssistantMessage::text("你好！"),
            finish_reason: Some(FinishReason::Stop),
        });
        resp.usage = Some(Usage::new(10, 3));

        let v: Value = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["object"], "chat.completion");
        assert_eq!(v["choices"][0]["message"]["role"], "assistant");
        assert_eq!(v["choices"][0]["message"]["content"], "你好！");
        assert_eq!(v["choices"][0]["finish_reason"], "stop");
        assert_eq!(v["usage"]["total_tokens"], 13);
    }

    #[test]
    fn content_chunk_shape() {
        let chunk = ChatCompletionChunk::content("c1", "qwen", 1, "你");
        let v: Value = serde_json::to_value(&chunk).unwrap();
        assert_eq!(v["object"], "chat.completion.chunk");
        assert_eq!(v["choices"][0]["delta"]["content"], "你");
        assert!(v["choices"][0]["finish_reason"].is_null());
        assert!(v.get("usage").is_none());
    }

    #[test]
    fn finish_and_usage_chunks() {
        let finish = ChatCompletionChunk::finish("c1", "qwen", 1, FinishReason::Length);
        let v: Value = serde_json::to_value(&finish).unwrap();
        assert_eq!(v["choices"][0]["finish_reason"], "length");
        assert_eq!(v["choices"][0]["delta"], json!({}));

        let usage = ChatCompletionChunk::usage("c1", "qwen", 1, Usage::new(4, 2));
        let v: Value = serde_json::to_value(&usage).unwrap();
        assert_eq!(v["choices"], json!([]));
        assert_eq!(v["usage"]["total_tokens"], 6);
    }

    #[test]
    fn include_usage_emits_null_usage_until_final_chunk() {
        let chunk = ChatCompletionChunk::content("c1", "qwen", 1, "hi").with_include_usage(true);
        let v: Value = serde_json::to_value(&chunk).unwrap();
        assert!(v.get("usage").is_some_and(Value::is_null));

        let finish = ChatCompletionChunk::finish("c1", "qwen", 1, FinishReason::Stop)
            .with_include_usage(true);
        let v: Value = serde_json::to_value(&finish).unwrap();
        assert!(v.get("usage").is_some_and(Value::is_null));

        let usage = ChatCompletionChunk::usage("c1", "qwen", 1, Usage::new(4, 2));
        let v: Value = serde_json::to_value(&usage).unwrap();
        assert_eq!(v["usage"]["total_tokens"], 6);
    }

    #[test]
    fn prompt_accepts_openapi_variants() {
        let tokens: Prompt = serde_json::from_value(json!([1, 2, 3])).unwrap();
        assert!(tokens.is_tokens());
        assert!(tokens.single().is_none());

        let batches: Prompt = serde_json::from_value(json!([[1, 2], [3]])).unwrap();
        assert!(batches.is_tokens());

        let single: Prompt = serde_json::from_value(json!(["only"])).unwrap();
        assert!(!single.is_tokens());
        assert_eq!(single.single(), Some("only"));
    }

    #[test]
    fn embeddings_validate_empty_and_token_inputs() {
        let base = json!({ "model": "m" });
        let with_input = |input: Value| {
            let mut v = base.clone();
            v["input"] = input;
            serde_json::from_value::<EmbeddingsRequest>(v).unwrap()
        };
        assert!(with_input(json!("")).texts().is_none());
        assert!(with_input(json!(["a", ""])).texts().is_none());
        assert!(with_input(json!([])).texts().is_none());
        assert!(with_input(json!([12, 34])).texts().is_none());
        assert_eq!(with_input(json!(["a", "b"])).texts().unwrap(), ["a", "b"]);

        let mut req = with_input(json!("hello"));
        assert!(!req.wants_base64());
        req.encoding_format = Some(EncodingFormat::Base64);
        assert!(req.wants_base64());
    }

    #[test]
    fn sse_done_marker() {
        assert_eq!(SSE_DONE, "[DONE]");
    }

    #[test]
    fn model_list_shape() {
        let list = ModelList::new(vec![Model::new("qwen", "bicycle", 0)]);
        let v: Value = serde_json::to_value(&list).unwrap();
        assert_eq!(v["object"], "list");
        assert_eq!(v["data"][0]["object"], "model");
        assert_eq!(v["data"][0]["owned_by"], "bicycle");
    }

    #[test]
    fn error_shape() {
        let err = ErrorResponse::new(
            "invalid_request_error",
            "bad model",
            Some("model"),
            Some("model_not_found"),
        );
        let v: Value = serde_json::to_value(&err).unwrap();
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert_eq!(v["error"]["param"], "model");
        assert_eq!(v["error"]["code"], "model_not_found");
    }
}
