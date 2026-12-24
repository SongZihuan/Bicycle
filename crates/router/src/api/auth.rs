//! Authentication helpers: API-key middleware for `/v1` and pairing-token
//! checks for `/control` and the model file server.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::Response,
};
use axum_extra::{
    TypedHeader, headers::Authorization, headers::authorization::Bearer,
    typed_header::TypedHeaderRejection,
};

use crate::{
    api::{RouterError, errors::openai_error},
    control::{
        access::api_keys::{ApiPrincipal, SCOPE_CONVERSATIONS, SCOPE_INFERENCE},
        access::pairing::constant_time_eq,
    },
    state::AppState,
};

/// Require a valid key on `/v1/*`.
///
/// Accepted secrets, in order: the legacy single key from the config
/// (`[api] key`, then `auth_token`) and any active stored key. With neither
/// configured the API stays open (development mode).
pub async fn require_api_key(
    State(state): State<AppState>,
    bearer: Result<TypedHeader<Authorization<Bearer>>, TypedHeaderRejection>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Result<Response, Response> {
    let legacy = state
        .config
        .api
        .key
        .as_deref()
        .or(state.config.auth_token.as_deref());
    // A missing or non-Bearer `Authorization` header falls back to `api-key` /
    // `x-api-key` (and ultimately 401) rather than failing extractor decoding.
    let bearer = bearer.ok();
    let provided = provided_token(bearer.as_ref().map(|auth| auth.token()), &headers);

    let mut principal = None;
    if let Some(token) = provided {
        if let Some(expected) = legacy
            && constant_time_eq(token, expected)
        {
            principal = Some(ApiPrincipal::legacy());
        }
        if principal.is_none() {
            principal = state.api_keys.verify(token);
        }
    }
    let open = legacy.is_none() && state.api_keys.allows_anonymous();
    let Some(principal) = principal.or_else(|| open.then(ApiPrincipal::legacy)) else {
        return Err(openai_error(
            StatusCode::UNAUTHORIZED,
            "invalid_request_error",
            "Invalid API key.",
            None,
            Some("invalid_api_key"),
        ));
    };

    // Coarse scopes: history management and inference are separable.
    let required = if request.uri().path().starts_with("/v1/conversations") {
        SCOPE_CONVERSATIONS
    } else {
        SCOPE_INFERENCE
    };
    if !principal.allows(required) {
        return Err(openai_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            format!("This API key cannot use the {required:?} scope."),
            None,
            Some("insufficient_permissions"),
        ));
    }
    Ok(next.run(request).await)
}

/// Bearer token (decoded by [`TypedHeader`]), the Azure-style `api-key` header,
/// or the Anthropic `x-api-key` header.
fn provided_token<'a>(bearer: Option<&'a str>, headers: &'a HeaderMap) -> Option<&'a str> {
    bearer.or_else(|| {
        headers
            .get("api-key")
            .or_else(|| headers.get("x-api-key"))
            .and_then(|value| value.to_str().ok())
    })
}

pub fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), RouterError> {
    let expected = &state.pairing.identity().token;
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match provided {
        Some(token) if constant_time_eq(token, expected) => Ok(()),
        _ => Err(RouterError::Unauthorized),
    }
}
