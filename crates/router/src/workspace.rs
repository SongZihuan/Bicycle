//! Router-side workspace configuration over the shared `bicycle-llm` sandbox.
//!
//! Path validation, whole-file and windowed reads, recursive listings and
//! workspace selection all live in [`bicycle_llm::workspace`]. Only the
//! router-specific root discovery (config + `sessions.db`) stays here.

use std::path::PathBuf;

pub use bicycle_llm::workspace::*;

/// All extra workspace roots allowed besides `<data_dir>/workspace`:
/// `[agent] workspace_roots` from config plus directories added from the
/// console, canonicalized and deduplicated.
pub async fn workspace_roots(
    config: &crate::config::RouterConfig,
    sessions: &crate::conversations::store::SessionStore,
) -> Vec<PathBuf> {
    let stored = sessions.list_workspace_roots().await.unwrap_or_else(|err| {
        tracing::warn!(%err, "cannot load stored workspace roots");
        Vec::new()
    });
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in config.agent.workspace_roots.iter().cloned().chain(stored) {
        if let Ok(canonical) = root.canonicalize()
            && !roots.contains(&canonical)
        {
            roots.push(canonical);
        }
    }
    roots
}
