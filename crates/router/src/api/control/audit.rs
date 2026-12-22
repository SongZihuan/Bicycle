//! `GET /control/audit` HTTP handler (transport adapter over [`crate::agent::audit::AuditLog`]).

use axum::{Json, extract::State, http::HeaderMap};
use axum_extra::extract::Query;
use serde::Deserialize;

use crate::{
    agent::audit::AuditEntry,
    api::{RouterError, auth::authorize},
    state::AppState,
};

/// Query parameters of `GET /control/audit`.
#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

/// `GET /control/audit`
pub async fn list_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Vec<AuditEntry>>, RouterError> {
    authorize(&state, &headers)?;
    let limit = query.limit.unwrap_or(50);
    let offset = query.offset.unwrap_or(0);
    Ok(Json(state.audit.list(limit, offset).await?))
}
