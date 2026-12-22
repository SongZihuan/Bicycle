//! Knowledge base console handlers (`/control/kb/*`) and console query.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};

use crate::{
    api::{
        auth::authorize,
        errors::{control_error, kb_error, kb_service_error_response},
    },
    kb::service::{
        self, AddDocumentRequest, ChunkQuery, CreateCollectionRequest, KbQueryRequest,
        SearchRequest, SearchResponse,
    },
    kb::{KbChunk, KbCollection, KbDocument},
    state::AppState,
};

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
    service::create_collection(&state.kb_context(), &req.name, &req.embedding_model)
        .await
        .map(Json)
        .map_err(kb_service_error_response)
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
    service::add_document(&state.kb_context(), &collection_id, &req.name, &req.content)
        .await
        .map(Json)
        .map_err(kb_service_error_response)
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
    let hits = service::search(&state.kb_context(), &collection_id, &req.query, req.top_k)
        .await
        .map_err(kb_service_error_response)?;
    Ok(Json(SearchResponse { hits }))
}

/// `POST /control/kb/query`: pairing-token variant of `/v1/kb/query`.
pub async fn console_query(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<KbQueryRequest>,
) -> Response {
    if let Err(response) = authorize(&state, &headers) {
        return response;
    }
    match service::query(&state.kb_context(), req).await {
        Ok(answer) => Json(answer).into_response(),
        Err(err) => kb_service_error_response(err),
    }
}
