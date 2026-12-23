//! `/control/*` pairing-token-protected console endpoints.

pub mod agents;
pub mod api_keys;
pub mod downloads;
pub mod kb;
pub mod logs;
pub mod overview;
pub mod pairing;
pub mod sessions;
pub mod workers;
pub mod workspace;

use axum::{
    Router,
    routing::{delete, get, patch, post, put},
};

use crate::state::AppState;

pub fn routes(_state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/control/overview", get(overview::overview))
        .route(
            "/control/devices/{device_id}",
            patch(workers::rename_device).delete(workers::remove_device),
        )
        .route(
            "/control/workers/{device_id}/load",
            post(workers::load_worker),
        )
        .route(
            "/control/workers/{device_id}/unload",
            post(workers::unload_worker),
        )
        .route(
            "/control/workers/{device_id}/switch",
            post(workers::switch_worker),
        )
        .route(
            "/control/workers/{device_id}/sync",
            post(workers::sync_worker),
        )
        .route(
            "/control/workers/{device_id}/sampling",
            put(workers::set_worker_sampling),
        )
        .route(
            "/control/workers/{device_id}/delete-model",
            post(workers::delete_worker_model),
        )
        .route("/control/pairing", get(pairing::pairing))
        .route("/control/pairing/rotate", post(pairing::rotate_pairing))
        .route("/control/pairing/requests", get(pairing::pairing_requests))
        .route(
            "/control/pairing/requests/{id}",
            post(pairing::decide_pairing_request),
        )
        .route(
            "/control/downloads",
            get(downloads::list_downloads).delete(downloads::clear_downloads),
        )
        .route("/control/downloads/events", get(downloads::download_events))
        .route(
            "/control/downloads/{model_id}",
            post(downloads::start_download),
        )
        .route(
            "/control/downloads/{model_id}/cancel",
            post(downloads::cancel_download),
        )
        .route(
            "/control/models/{model_id}",
            delete(downloads::delete_model),
        )
        .route(
            "/control/models/{model_id}/sources/probe",
            post(downloads::probe_model_sources),
        )
        .route("/control/logs", get(logs::logs))
        .route(
            "/control/sessions",
            get(sessions::list_sessions).post(sessions::create_session),
        )
        .route(
            "/control/sessions/{id}",
            get(sessions::session_detail)
                .patch(sessions::update_session)
                .delete(sessions::delete_session),
        )
        .route(
            "/control/sessions/{id}/messages",
            post(sessions::send_message),
        )
        .route("/control/sessions/{id}/stop", post(sessions::stop_message))
        .route(
            "/control/agents",
            get(agents::list_agents).post(agents::create_agent),
        )
        .route(
            "/control/agents/{id}",
            get(agents::get_agent)
                .patch(agents::update_agent)
                .delete(agents::delete_agent),
        )
        .route(
            "/control/api-keys",
            get(api_keys::list_keys).post(api_keys::create_key),
        )
        .route(
            "/control/api-keys/{id}",
            get(api_keys::get_key)
                .patch(api_keys::update_key)
                .delete(api_keys::delete_key),
        )
        .route("/control/api-keys/{id}/rotate", post(api_keys::rotate_key))
        .route(
            "/control/kb/collections",
            get(kb::list_collections).post(kb::create_collection),
        )
        .route(
            "/control/kb/collections/{id}",
            delete(kb::delete_collection),
        )
        .route(
            "/control/kb/collections/{id}/documents",
            get(kb::list_documents).post(kb::add_document),
        )
        .route("/control/kb/collections/{id}/search", post(kb::search))
        .route("/control/kb/query", post(kb::console_query))
        .route("/control/kb/documents/{id}/chunks", get(kb::list_chunks))
        .route("/control/kb/documents/{id}", delete(kb::delete_document))
        .route("/control/workspace", get(workspace::list))
        .route("/control/workspace/file", get(workspace::file))
        .route(
            "/control/workspace/dirs",
            get(workspace::dirs).post(workspace::create_dir),
        )
        .route("/control/workspace/roots", post(workspace::add_root))
        .route("/control/workspace/browse", get(workspace::browse))
}
