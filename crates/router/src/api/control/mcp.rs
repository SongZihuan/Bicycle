//! `GET /control/mcp` HTTP handler (transport adapter over [`crate::agent::mcp::McpManager`]).

use axum::{Json, extract::State, http::HeaderMap};

use crate::{
    agent::mcp::McpServerStatus,
    api::{RouterError, auth::authorize},
    state::AppState,
};

/// Connected MCP servers and their tools, guarded by the pairing token.
pub async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<McpServerStatus>>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(state.mcp.status()))
}
