//! Splitting long conversation text into small, line-addressable windows.
//!
//! Small models cannot usefully read a whole large file in one prompt. Chunks
//! keep their original line range, so an agent can cite a chunk and later ask
//! for the exact lines again instead of trusting the model to remember text.

/// One chunk of a larger text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChunk {
    /// Zero-based position in the chunk list.
    pub index: usize,
    /// First source line (1-based, inclusive).
    pub start_line: usize,
    /// Last source line (1-based, inclusive).
    pub end_line: usize,
    /// Exact source text of this window.
    pub text: String,
}

impl TextChunk {
    pub fn chars(&self) -> usize {
        self.text.chars().count()
    }
}

/// Split `text` into windows of at most `max_chars` characters with up to
/// `overlap` characters repeated between neighbours.
///
/// Boundaries prefer a blank line, then a line break, then sentence
/// punctuation; a single enormous line is hard-split at a character boundary.
/// Every returned window is non-empty, so splitting always terminates.
pub fn split_text(text: &str, max_chars: usize, overlap: usize) -> Vec<TextChunk> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars.max(1);
    let overlap = overlap.min(max_chars / 2);
    let line_starts = line_starts(text);
    let len = text.len();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut chunks = Vec::new();

    while start < len {
        let hard_end = advance_chars(text, start, max_chars);
        let mut end = hard_end;
        if hard_end < len {
            let min_keep = start + (hard_end - start) / 2;
            if let Some(found) = text[start..hard_end].rfind("\n\n") {
                if start + found + 2 >= min_keep {
                    end = start + found + 2;
                }
            } else if let Some(found) = text[start..hard_end].rfind('\n') {
                if start + found + 1 >= min_keep {
                    end = start + found + 1;
                }
            } else if let Some((found, ch)) = text[start..hard_end]
                .char_indices()
                .rev()
                .find(|(_, ch)| matches!(ch, '。' | '！' | '？' | '.' | '!' | '?' | ';' | '；'))
            {
                let after = start + found + ch.len_utf8();
                if after >= min_keep {
                    end = after;
                }
            }
        }
        // A boundary search must never produce an empty window.
        if end <= start {
            end = hard_end.max(advance_chars(text, start, 1));
        }

        let start_line = line_of(&line_starts, start) + 1;
        let end_line = line_of(&line_starts, end.saturating_sub(1)) + 1;
        chunks.push(TextChunk {
            index,
            start_line,
            end_line,
            text: text[start..end].to_owned(),
        });
        index += 1;

        if end >= len {
            break;
        }
        let window_chars = text[start..end].chars().count();
        let step = window_chars.saturating_sub(overlap).max(1);
        let desired = advance_chars(text, start, step);
        // Prefer the next full line after the desired overlap point.
        start = match text[desired..end.min(len)].find('\n') {
            Some(found) => desired + found + 1,
            None => desired,
        };
        if start >= len {
            break;
        }
    }
    chunks
}

/// Byte offset after `count` characters starting at `start`.
fn advance_chars(text: &str, start: usize, count: usize) -> usize {
    if count == 0 {
        return start;
    }
    text[start..]
        .char_indices()
        .nth(count)
        .map(|(offset, _)| start + offset)
        .unwrap_or(text.len())
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(index, _)| index + 1))
        .filter(|start| *start < text.len())
        .collect()
}

fn line_of(starts: &[usize], byte: usize) -> usize {
    starts
        .partition_point(|start| *start <= byte)
        .saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_text_has_no_chunks() {
        assert!(split_text("", 100, 10).is_empty());
    }

    #[test]
    fn windows_are_bounded_and_cover_the_source() {
        let text = (1..=200)
            .map(|line| format!("第 {line} 行：small model context management"))
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = split_text(&text, 180, 30);
        assert!(chunks.len() > 5);
        assert!(chunks.iter().all(|chunk| chunk.chars() <= 180));
        assert_eq!(chunks.first().unwrap().start_line, 1);
        assert_eq!(chunks.last().unwrap().end_line, 200);
        for pair in chunks.windows(2) {
            assert!(pair[1].start_line <= pair[0].end_line + 1);
        }
        // Every source line appears in at least one window.
        for line in 1..=200 {
            assert!(
                chunks
                    .iter()
                    .any(|chunk| chunk.start_line <= line && line <= chunk.end_line),
                "line {line} is missing"
            );
        }
    }

    #[test]
    fn one_huge_line_is_hard_split() {
        let text = "字".repeat(1000);
        let chunks = split_text(&text, 120, 20);
        assert!(chunks.len() >= 8);
        assert!(chunks.iter().all(|chunk| chunk.chars() <= 120));
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks[0].end_line, 1);
    }

    #[test]
    fn overlap_never_stalls() {
        let text = "a".repeat(10);
        let chunks = split_text(&text, 4, 4);
        assert!(chunks.len() >= 3);
        assert!(chunks.iter().all(|chunk| !chunk.text.is_empty()));
        // Every window is a substring of the source and the last one reaches
        // the end; overlap may repeat characters, which is intentional.
        assert!(chunks.iter().all(|chunk| text.contains(&chunk.text)));
        assert!(text.ends_with(&chunks.last().unwrap().text));
    }
}
