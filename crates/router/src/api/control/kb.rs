//! Knowledge base console handlers (`/control/kb/*`) and console query.

use axum::{
    Json,
    extract::{Path, State},
    http::HeaderMap,
};
use axum_extra::extract::Query;

use crate::{
    api::{RouterError, auth::authorize},
    kb::{
        KbChunk, KbCollection, KbDocument,
        service::{
            self, AddDocumentRequest, ChunkQuery, CreateCollectionRequest, KbQueryRequest,
            KbQueryResponse, SearchRequest, SearchResponse,
        },
    },
    state::AppState,
};

/// `GET /control/kb/collections`
pub async fn list_collections(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<KbCollection>>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(state.kb.list_collections().await?))
}

/// `POST /control/kb/collections`
pub async fn create_collection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateCollectionRequest>,
) -> Result<Json<KbCollection>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(
        service::create_collection(&state.kb_context(), &req.name, &req.embedding_model).await?,
    ))
}

/// `DELETE /control/kb/collections/{id}`
pub async fn delete_collection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, RouterError> {
    authorize(&state, &headers)?;
    if !state.kb.delete_collection(&id).await? {
        return Err(RouterError::not_found(format!(
            "collection {id:?} not found"
        )));
    }
    Ok(Json(serde_json::json!({ "deleted": id })))
}

/// `GET /control/kb/collections/{id}/documents`
pub async fn list_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(collection_id): Path<String>,
) -> Result<Json<Vec<KbDocument>>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(state.kb.list_documents(&collection_id).await?))
}

/// `POST /control/kb/collections/{id}/documents`: chunk, embed and store.
pub async fn add_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Json(req): Json<AddDocumentRequest>,
) -> Result<Json<KbDocument>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(
        service::add_document(&state.kb_context(), &collection_id, &req.name, &req.content).await?,
    ))
}

/// `GET /control/kb/documents/{id}/chunks`: what was stored, in chunk order.
pub async fn list_chunks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(document_id): Path<String>,
    Query(query): Query<ChunkQuery>,
) -> Result<Json<Vec<KbChunk>>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(
        state
            .kb
            .list_chunks(
                &document_id,
                query.limit.unwrap_or(200),
                query.offset.unwrap_or(0),
            )
            .await?,
    ))
}

/// `DELETE /control/kb/documents/{id}`
pub async fn delete_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, RouterError> {
    authorize(&state, &headers)?;
    if !state.kb.delete_document(&id).await? {
        return Err(RouterError::not_found(format!("document {id:?} not found")));
    }
    Ok(Json(serde_json::json!({ "deleted": id })))
}

/// `POST /control/kb/collections/{id}/search`: retrieval only (UI preview).
pub async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Json(req): Json<SearchRequest>,
) -> Result<Json<SearchResponse>, RouterError> {
    authorize(&state, &headers)?;
    let hits = service::search(&state.kb_context(), &collection_id, &req.query, req.top_k).await?;
    Ok(Json(SearchResponse { hits }))
}

/// `POST /control/kb/query`: pairing-token variant of `/v1/kb/query`.
pub async fn console_query(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<KbQueryRequest>,
) -> Result<Json<KbQueryResponse>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(service::query(&state.kb_context(), req).await?))
}
