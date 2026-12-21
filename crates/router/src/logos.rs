//! Builtin model-family logo marks.
//!
//! These are custom family marks (not official brand logos), embedded in the
//! binary and served by `GET /model-logos/{id}` so every client renders the
//! same one without shipping its own assets.

/// Known logo keys.
pub const KEYS: &[&str] = &[
    "qwen", "llama", "gemma", "phi", "deepseek", "minicpm", "minilm", "bge", "nomic",
];

/// SVG mark for a logo key; unknown keys get the generic mark.
pub fn builtin(key: &str) -> &'static str {
    match key {
        "qwen" => include_str!("../assets/logos/qwen.svg"),
        "llama" => include_str!("../assets/logos/llama.svg"),
        "gemma" => include_str!("../assets/logos/gemma.svg"),
        "phi" => include_str!("../assets/logos/phi.svg"),
        "deepseek" => include_str!("../assets/logos/deepseek.svg"),
        "minicpm" => include_str!("../assets/logos/minicpm.svg"),
        "minilm" => include_str!("../assets/logos/minilm.svg"),
        "bge" => include_str!("../assets/logos/bge.svg"),
        "nomic" => include_str!("../assets/logos/nomic.svg"),
        _ => include_str!("../assets/logos/generic.svg"),
    }
}

/// Which mark a model gets: its explicit logo key first, then a family match.
pub fn key(logo: Option<&str>, family: Option<&str>) -> &'static str {
    for candidate in logo.into_iter().chain(family) {
        let lower = candidate.to_ascii_lowercase();
        if let Some(key) = KEYS.iter().find(|key| lower.contains(**key)) {
            return key;
        }
    }
    "generic"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mark_is_an_svg() {
        for key in KEYS.iter().copied().chain(["generic", "unknown"]) {
            let svg = builtin(key);
            assert!(svg.starts_with("<svg"), "{key}");
            assert!(svg.contains("viewBox"), "{key}");
        }
    }

    #[test]
    fn family_selects_a_mark() {
        assert_eq!(key(None, Some("qwen2.5")), "qwen");
        assert_eq!(key(None, Some("llama3.2")), "llama");
        assert_eq!(key(None, Some("embeddinggemma")), "gemma");
        assert_eq!(key(None, Some("nomic-embed")), "nomic");
        assert_eq!(key(Some("bge"), None), "bge");
        assert_eq!(key(None, None), "generic");
    }
}
