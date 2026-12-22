//! Unit tests extracted from `src/` module `api::errors`.
//! Source module: `api::errors`

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bicycle_router::api::errors::*;
use bicycle_router::{
    agent::workspace::WorkspaceError, control::worker_link::LinkError,
    conversations::store::SessionError, inference::chat::ChatError,
};
use std::io;

async fn body_text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn workspace_error_separates_client_faults_from_internal_failures() {
    let bad_request = WorkspaceError::PathEscape {
        path: "../x".to_owned(),
    }
    .into_response();
    assert_eq!(bad_request.status(), StatusCode::BAD_REQUEST);

    let internal_failure = WorkspaceError::CreateRoot {
        source: io::Error::other("/private/internal/path"),
    }
    .into_response();
    assert_eq!(internal_failure.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = body_text(internal_failure).await;
    assert!(text.contains("internal server error"), "{text}");
    assert!(!text.contains("/private/internal/path"), "{text}");
}

#[tokio::test]
async fn router_error_aggregates_via_question_mark_and_renders_control_envelope() {
    fn workspace_call() -> Result<(), RouterError> {
        let result: Result<(), WorkspaceError> = Err(WorkspaceError::PathEscape {
            path: "../secret".to_owned(),
        });
        result?;
        Ok(())
    }
    fn store_call() -> Result<(), RouterError> {
        let result: Result<(), SessionError> = Err(SessionError::Sqlite(sqlx::Error::RowNotFound));
        result?;
        Ok(())
    }

    let response = workspace_call().unwrap_err().into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_text(response).await;
    assert!(body.contains("escapes the workspace"), "{body}");

    let response = store_call().unwrap_err().into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert_eq!(body, r#"{"error":"internal server error"}"#);
}

#[test]
fn chat_and_link_errors_have_distinct_envelopes_per_surface() {
    let chat_link = ChatError::Link(LinkError::Offline("dev-1".to_owned())).into_response();
    assert_eq!(chat_link.status(), StatusCode::SERVICE_UNAVAILABLE);

    let console_link = LinkError::Offline("dev-1".to_owned()).into_response();
    assert_eq!(console_link.status(), StatusCode::NOT_FOUND);

    let aggregated_link = RouterError::from(LinkError::Offline("dev-1".to_owned())).into_response();
    assert_eq!(aggregated_link.status(), StatusCode::NOT_FOUND);
}
