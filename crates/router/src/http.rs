//! Compatibility facade: [`AppState`] now lives in [`crate::state`] and HTTP
//! routing in [`crate::api`]. Kept so existing `bicycle_router::http::...` paths
//! (integration tests, callers) continue to resolve.

pub use crate::api::{OpenAiJson, build_router};
pub use crate::state::AppState;
