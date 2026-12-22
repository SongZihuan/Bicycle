//! Character-based document chunking for ingestion.

/// Characters per chunk when a document is ingested.
pub const DEFAULT_CHUNK_CHARS: usize = 800;
/// Characters repeated between hard-split chunks of one long paragraph.
pub const DEFAULT_CHUNK_OVERLAP: usize = 120;

/// Split `text` into chunks of at most `max_chars` characters.
///
/// Paragraphs are kept whole while they fit; a paragraph longer than
/// `max_chars` is hard-split into overlapping windows. Whitespace-only input
/// yields no chunks.
pub fn chunk_text(text: &str, max_chars: usize, overlap: usize) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars.max(64);
    let overlap = overlap.min(max_chars / 2);

    let mut chunks = Vec::new();
    let mut current = String::new();
    for paragraph in text.split("\n\n") {
        let paragraph = paragraph.trim();
        if paragraph.is_empty() {
            continue;
        }
        if paragraph.chars().count() > max_chars {
            if !current.trim().is_empty() {
                chunks.push(current.trim().to_owned());
                current.clear();
            }
            chunks.extend(hard_split(paragraph, max_chars, overlap));
            continue;
        }
        let used = if current.is_empty() {
            0
        } else {
            current.chars().count() + 1
        };
        if used + paragraph.chars().count() > max_chars && !current.is_empty() {
            chunks.push(current.trim().to_owned());
            current.clear();
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(paragraph);
    }
    if !current.trim().is_empty() {
        chunks.push(current.trim().to_owned());
    }
    chunks
}

/// Fixed-size windows with `overlap` characters repeated between neighbours.
fn hard_split(text: &str, max_chars: usize, overlap: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let step = max_chars.saturating_sub(overlap).max(1);
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + max_chars).min(chars.len());
        pieces.push(chars[start..end].iter().collect());
        if end == chars.len() {
            break;
        }
        start += step;
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_keep_paragraphs_and_split_long_ones() {
        let short = "第一段。\n\n第二段。";
        assert_eq!(chunk_text(short, 800, 120), vec!["第一段。\n第二段。"]);

        let long: String = "字".repeat(200);
        let chunks = chunk_text(&long, 64, 16);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.chars().count() <= 64));
        // The overlap repeats the tail of one window at the head of the next.
        let first: Vec<char> = chunks[0].chars().collect();
        let second: Vec<char> = chunks[1].chars().collect();
        assert_eq!(&first[48..64], &second[..16]);

        assert!(chunk_text("   \n\n ", 800, 120).is_empty());
    }
}
