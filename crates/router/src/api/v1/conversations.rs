//! OpenAI-compatible Conversations API (`/v1/conversations`).
//!
//! Conversations are the OpenAI-facing name for the router's chat sessions:
//! `conversation_id` == `session_id`, and conversation items are stored
//! messages. The desktop UI keeps its richer `/control/sessions` surface; this one
//! follows the OpenAI wire shapes so standard clients can manage history.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_extra::extract::Query;
use bicycle_protocol::openai::{
    Conversation, ConversationCreateRequest, ConversationDeleted, ConversationItem,
    ConversationItemInput, ConversationList, ConversationUpdateRequest, ErrorResponse, ItemContent,
    ItemCreateRequest, ItemList,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    conversations::store::{
        DEFAULT_TITLE, MessageMeta, MessageStatus, SessionSummary, StoredMessage,
    },
    state::AppState,
};
const DEFAULT_PAGE: usize = 20;
const MAX_PAGE: usize = 100;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    /// Cursor: id of the last object of the previous page.
    #[serde(default)]
    pub after: Option<String>,
    /// `asc` or `desc` (default).
    #[serde(default)]
    pub order: Option<String>,
    /// Bicycle extension: filter conversations by title.
    #[serde(default)]
    pub q: Option<String>,
}

fn page_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE)
}

fn ascending(order: Option<&str>) -> bool {
    matches!(order, Some("asc" | "ascending"))
}

// ============================================================================
// Conversations
// ============================================================================

/// `POST /v1/conversations`
pub async fn create_conversation(
    State(state): State<AppState>,
    Json(request): Json<ConversationCreateRequest>,
) -> Response {
    let metadata = match request.metadata {
        Some(value) => match normalize_metadata(value) {
            Ok(metadata) => metadata,
            Err(response) => return response,
        },
        None => Map::new(),
    };
    let title = metadata
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_TITLE);
    let model = request.model.as_deref().unwrap_or_default();

    let session = match state.sessions.create(model, title).await {
        Ok(session) => session,
        Err(err) => return internal(err),
    };
    if !metadata.is_empty()
        && let Err(err) = state
            .sessions
            .set_metadata(&session.id, &Value::Object(metadata))
            .await
    {
        return internal(err);
    }

    if let Some(items) = request.items
        && let Err(response) = append_items(&state, &session.id, items).await
    {
        // Do not leave an empty conversation behind a failed create.
        let _ = state.sessions.delete(&session.id).await;
        return response;
    }

    match conversation(&state, &session.id).await {
        Ok(Some(conversation)) => Json(conversation).into_response(),
        Ok(None) => not_found("conversation", &session.id),
        Err(err) => internal(err),
    }
}

/// `GET /v1/conversations`
pub async fn list_conversations(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Response {
    let page = match state
        .sessions
        .list_page_ordered(
            page_limit(query.limit),
            query.after.as_deref(),
            query.q.as_deref(),
            ascending(query.order.as_deref()),
        )
        .await
    {
        Ok(page) => page,
        Err(err) => return internal(err),
    };
    let has_more = page.next_cursor.is_some();
    let mut data = Vec::with_capacity(page.sessions.len());
    for session in page.sessions {
        match conversation_from_summary(&state, session).await {
            Ok(conversation) => data.push(conversation),
            Err(err) => return internal(err),
        }
    }
    Json(ConversationList::new(data, has_more)).into_response()
}

/// `GET /v1/conversations/{id}`
pub async fn get_conversation(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match conversation(&state, &id).await {
        Ok(Some(conversation)) => Json(conversation).into_response(),
        Ok(None) => not_found("conversation", &id),
        Err(err) => internal(err),
    }
}

/// `POST|PATCH /v1/conversations/{id}`
pub async fn update_conversation(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<ConversationUpdateRequest>,
) -> Response {
    match state.sessions.get(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found("conversation", &id),
        Err(err) => return internal(err),
    }
    if let Some(metadata) = request.metadata {
        let metadata = match normalize_metadata(metadata) {
            Ok(metadata) => metadata,
            Err(response) => return response,
        };
        if let Some(title) = metadata.get("title").and_then(Value::as_str)
            && let Err(err) = state.sessions.rename(&id, title).await
        {
            return internal(err);
        }
        if let Err(err) = state
            .sessions
            .set_metadata(&id, &Value::Object(metadata))
            .await
        {
            return internal(err);
        }
    }
    match conversation(&state, &id).await {
        Ok(Some(conversation)) => Json(conversation).into_response(),
        Ok(None) => not_found("conversation", &id),
        Err(err) => internal(err),
    }
}

/// `DELETE /v1/conversations/{id}`
pub async fn delete_conversation(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.sessions.delete(&id).await {
        Ok(true) => {
            state.scheduler.lock().await.release_session(&id);
            Json(ConversationDeleted::new(id)).into_response()
        }
        Ok(false) => not_found("conversation", &id),
        Err(err) => internal(err),
    }
}

// ============================================================================
// Items
// ============================================================================

/// `POST /v1/conversations/{id}/items`
pub async fn create_items(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<ItemCreateRequest>,
) -> Response {
    match state.sessions.get(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found("conversation", &id),
        Err(err) => return internal(err),
    }
    if request.items.is_empty() {
        return bad_request("items is required", "items", "missing_required_parameter");
    }
    let created = match append_items(&state, &id, request.items).await {
        Ok(created) => created,
        Err(response) => return response,
    };
    Json(ItemList::new(created, false)).into_response()
}

/// `GET /v1/conversations/{id}/items`
pub async fn list_items(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<ListQuery>,
) -> Response {
    match state.sessions.get(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found("conversation", &id),
        Err(err) => return internal(err),
    }
    let cursor = match query.after.as_deref().map(parse_item_id).transpose() {
        Ok(cursor) => cursor.flatten(),
        Err(response) => return response,
    };
    let page = match state
        .sessions
        .messages_page_ordered(
            &id,
            cursor,
            page_limit(query.limit),
            ascending(query.order.as_deref()),
        )
        .await
    {
        Ok(page) => page,
        Err(err) => return internal(err),
    };
    let has_more = page.next_before.is_some();
    let data: Vec<ConversationItem> = page.messages.iter().map(item_from_message).collect();
    Json(ItemList::new(data, has_more)).into_response()
}

/// `GET /v1/conversations/{id}/items/{item_id}`
pub async fn get_item(
    State(state): State<AppState>,
    Path((id, item_id)): Path<(String, String)>,
) -> Response {
    let message_id = match parse_item_id(&item_id) {
        Ok(Some(message_id)) => message_id,
        Ok(None) => return not_found("item", &item_id),
        Err(response) => return response,
    };
    match state.sessions.message(&id, message_id).await {
        Ok(Some(message)) => Json(item_from_message(&message)).into_response(),
        Ok(None) => not_found("item", &item_id),
        Err(err) => internal(err),
    }
}

/// `DELETE /v1/conversations/{id}/items/{item_id}`
pub async fn delete_item(
    State(state): State<AppState>,
    Path((id, item_id)): Path<(String, String)>,
) -> Response {
    let message_id = match parse_item_id(&item_id) {
        Ok(Some(message_id)) => message_id,
        Ok(None) => return not_found("item", &item_id),
        Err(response) => return response,
    };
    match state.sessions.delete_message(&id, message_id).await {
        Ok(true) => Json(json!({
            "id": item_id,
            "object": "conversation.item.deleted",
            "deleted": true
        }))
        .into_response(),
        Ok(false) => not_found("item", &item_id),
        Err(err) => internal(err),
    }
}

// ============================================================================
// Mapping
// ============================================================================

/// Append conversation items as stored messages, in order.
async fn append_items(
    state: &AppState,
    session_id: &str,
    items: Vec<ConversationItemInput>,
) -> Result<Vec<ConversationItem>, Response> {
    let mut created = Vec::with_capacity(items.len());
    for input in items {
        if input.kind != "message" {
            return Err(bad_request(
                format!("unsupported item type {:?}", input.kind),
                "type",
                "unsupported_parameter",
            ));
        }
        let role = input.role.as_deref().unwrap_or("user");
        let role = match role {
            "user" | "assistant" | "system" | "developer" | "tool" => role,
            other => {
                return Err(bad_request(
                    format!("unsupported message role {other:?}"),
                    "role",
                    "unsupported_parameter",
                ));
            }
        };
        let text = input.text();
        let id = state
            .sessions
            .append_with(
                session_id,
                role,
                &text,
                MessageStatus::Complete,
                &MessageMeta::default(),
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| not_found("conversation", session_id))?;
        let stored = state
            .sessions
            .message(session_id, id)
            .await
            .map_err(internal)?
            .ok_or_else(|| not_found("item", &item_id(id)))?;
        created.push(item_from_message(&stored));
    }
    Ok(created)
}

async fn conversation(
    state: &AppState,
    id: &str,
) -> Result<Option<Conversation>, crate::conversations::store::SessionError> {
    match state.sessions.get(id).await? {
        Some(summary) => Ok(Some(conversation_from_summary(state, summary).await?)),
        None => Ok(None),
    }
}

async fn conversation_from_summary(
    state: &AppState,
    summary: SessionSummary,
) -> Result<Conversation, crate::conversations::store::SessionError> {
    let metadata = state
        .sessions
        .metadata(&summary.id)
        .await?
        .unwrap_or_else(|| json!({}));
    let metadata = with_title(metadata, &summary.title);
    Ok(Conversation::new(
        summary.id,
        millis_to_secs(summary.created_at),
        metadata,
    ))
}

/// Merge the session title into metadata (`title` is the session name).
fn with_title(metadata: Value, title: &str) -> Value {
    let mut map = match metadata {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    map.insert("title".into(), Value::String(title.to_owned()));
    Value::Object(map)
}

fn item_from_message(message: &StoredMessage) -> ConversationItem {
    let status = match message.status {
        MessageStatus::Complete => "completed",
        MessageStatus::Partial => "incomplete",
        MessageStatus::Error => "failed",
    };
    ConversationItem {
        id: item_id(message.id),
        object: bicycle_protocol::openai::OBJECT_CONVERSATION_ITEM.into(),
        kind: "message".into(),
        status: status.into(),
        role: Some(message.role.clone()),
        content: vec![ItemContent::text(
            if message.role == "assistant" {
                "output_text"
            } else {
                "input_text"
            },
            message.content.clone(),
        )],
        created_at: millis_to_secs(message.created_at),
    }
}

/// Public item id: `msg_<row id>`.
fn item_id(id: i64) -> String {
    format!("msg_{id}")
}

/// Parse `msg_<n>` (plain integers are accepted too).
fn parse_item_id(id: &str) -> Result<Option<i64>, Response> {
    let raw = id.strip_prefix("msg_").unwrap_or(id);
    match raw.parse::<i64>() {
        Ok(value) if value >= 0 => Ok(Some(value)),
        _ => Err(bad_request(
            format!("invalid item id {id:?}"),
            "item_id",
            "invalid_parameter",
        )),
    }
}

fn normalize_metadata(value: Value) -> Result<Map<String, Value>, Response> {
    match value {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        _ => Err(bad_request(
            "metadata must be a JSON object",
            "metadata",
            "invalid_parameter",
        )),
    }
}

fn millis_to_secs(millis: i64) -> u64 {
    (millis.max(0) as u64) / 1000
}

// ============================================================================
// Errors
// ============================================================================

fn openai_error(
    status: StatusCode,
    kind: &str,
    message: impl Into<String>,
    param: Option<&str>,
    code: Option<&str>,
) -> Response {
    (status, Json(ErrorResponse::new(kind, message, param, code))).into_response()
}

fn bad_request(message: impl Into<String>, param: &str, code: &str) -> Response {
    openai_error(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        message,
        Some(param),
        Some(code),
    )
}

fn not_found(kind: &str, id: &str) -> Response {
    openai_error(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        format!("{kind} {id:?} not found"),
        None,
        Some(&format!("{kind}_not_found")),
    )
}

fn internal(err: impl std::fmt::Display) -> Response {
    tracing::error!(%err, "conversation request failed");
    openai_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "Internal server error.",
        None,
        Some("internal_error"),
    )
}

#[cfg(test)]
mod tests {
    use super::parse_item_id;
    use super::with_title;
    use super::*;
    use bicycle_protocol::openai::ItemContentInput;
    use serde_json::{Value, json};

    #[test]
    fn item_ids_roundtrip() {
        assert_eq!(item_id(42), "msg_42");
        assert_eq!(parse_item_id("msg_42").unwrap(), Some(42));
        assert_eq!(parse_item_id("42").unwrap(), Some(42));
        assert!(parse_item_id("nope").is_err());
    }

    #[test]
    fn title_is_merged_into_metadata() {
        let merged = with_title(json!({ "origin": "cli" }), "Hello");
        assert_eq!(merged["title"], "Hello");
        assert_eq!(merged["origin"], "cli");
        let merged = with_title(Value::Null, "Only");
        assert_eq!(merged["title"], "Only");
    }

    #[test]
    fn content_input_accepts_text_and_parts() {
        let text: ItemContentInput = serde_json::from_value(json!("hi")).unwrap();
        assert_eq!(text.text(), "hi");
        let parts: ItemContentInput = serde_json::from_value(json!([
            { "type": "input_text", "text": "a" },
            { "type": "input_text", "text": "b" }
        ]))
        .unwrap();
        assert_eq!(parts.text(), "a\nb");
    }
}
