//! Unit tests extracted from `src/` module `logos`.
//! Source module: `logos`

use bicycle_router::logos::*;

#[test]
fn family_selects_a_mark() {
    assert_eq!(key(None, Some("qwen2.5")), "qwen");
    assert_eq!(key(None, Some("llama3.2")), "llama");
    assert_eq!(key(None, Some("embeddinggemma")), "gemma");
    assert_eq!(key(None, Some("nomic-embed")), "nomic");
    assert_eq!(key(Some("bge"), None), "bge");
    assert_eq!(key(None, None), "generic");
}
