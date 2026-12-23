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

/// Split `text` into windows bounded by *estimated tokens* rather than raw
/// characters, packing whole lines whenever possible.
///
/// English and source code tokenize to far fewer tokens per character than
/// Chinese. Splitting by characters underfills code chunks and multiplies the
/// number of map calls an on-device model must run; splitting by estimated
/// tokens keeps each chunk close to `max_tokens` for both scripts. `overlap_tokens`
/// of trailing lines are repeated in the next window for continuity.
/// Split `text` into windows bounded by *estimated tokens* rather than raw
/// characters, packing whole lines whenever possible.
///
/// English and source code tokenize to far fewer tokens per character than
/// Chinese. Splitting by characters underfills code chunks and multiplies the
/// number of map calls an on-device model must run; splitting by estimated
/// tokens keeps each chunk close to `max_tokens` for both scripts. `overlap_tokens`
/// of trailing lines are repeated in the next window for continuity.
pub fn split_text_by_tokens(
    text: &str,
    max_tokens: usize,
    overlap_tokens: usize,
) -> Vec<TextChunk> {
    use super::budget::estimate_tokens;

    if text.is_empty() {
        return Vec::new();
    }
    let max_tokens = max_tokens.max(16);
    let overlap_tokens = overlap_tokens.min(max_tokens / 3);
    let raw_lines: Vec<&str> = text.split('\n').collect();
    // Drop only the synthetic empty trailing piece after a final newline.
    let lines = if raw_lines.last().is_some_and(|last| last.is_empty()) {
        &raw_lines[..raw_lines.len() - 1]
    } else {
        &raw_lines[..]
    };

    let mut chunks = Vec::new();
    let mut cur: Vec<usize> = Vec::new();

    let flush = |cur: &mut Vec<usize>, chunks: &mut Vec<TextChunk>| {
        if cur.is_empty() {
            return;
        }
        let first = cur[0];
        let last = cur[cur.len() - 1];
        let body = lines[first..=last].join("\n");
        if !body.trim().is_empty() {
            chunks.push(TextChunk {
                index: chunks.len(),
                start_line: first + 1,
                end_line: last + 1,
                text: body,
            });
        }
        cur.clear();
    };

    for (i, line) in lines.iter().enumerate() {
        let line_tokens = estimate_tokens(line) + 1;
        if line_tokens > max_tokens {
            flush(&mut cur, &mut chunks);
            // 1 char costs at most 1 estimated token, so max_chars = max_tokens
            // guarantees every piece stays inside the token budget.
            for piece in split_text(line, max_tokens, overlap_tokens) {
                chunks.push(TextChunk {
                    index: chunks.len(),
                    start_line: i + 1,
                    end_line: i + 1,
                    text: piece.text,
                });
            }
            continue;
        }

        let cur_tokens: usize = cur.iter().map(|&idx| estimate_tokens(lines[idx]) + 1).sum();
        if !cur.is_empty() && cur_tokens + line_tokens > max_tokens {
            let overlap_indices: Vec<usize> = {
                let mut rev = Vec::new();
                let mut used = 0usize;
                for &idx in cur.iter().rev() {
                    let t = estimate_tokens(lines[idx]) + 1;
                    if used + t > overlap_tokens {
                        break;
                    }
                    used += t;
                    rev.push(idx);
                }
                rev.reverse();
                rev
            };
            flush(&mut cur, &mut chunks);
            cur = overlap_indices;
        }
        cur.push(i);
    }
    flush(&mut cur, &mut chunks);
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

    #[test]
    fn token_split_fits_budget_for_cjk_and_code() {
        use super::super::budget::estimate_tokens;

        let cjk = (1..=200)
            .map(|i| format!("第 {i} 行中文内容，用于测试按 token 分块的效果与行号范围。"))
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = split_text_by_tokens(&cjk, 120, 20);
        assert!(chunks.len() > 3);
        assert!(
            chunks
                .iter()
                .all(|c| estimate_tokens(&c.text) <= 120 || c.text.chars().count() <= 120)
        );
        assert_eq!(chunks.first().unwrap().start_line, 1);
        assert_eq!(chunks.last().unwrap().end_line, 200);
        assert!(
            chunks
                .windows(2)
                .all(|w| w[1].start_line <= w[0].end_line + 1)
        );

        // ASCII code: 120 tokens is ~480 chars, so lines should pack denser
        // than a naive 120-char splitter.
        let code = (1..=200)
            .map(|i| format!("pub fn function_number_{i}() -> u32 {{ {i} * 2 }}"))
            .collect::<Vec<_>>()
            .join("\n");
        let by_tokens = split_text_by_tokens(&code, 120, 12);
        let by_chars = split_text(&code, 120, 12);
        assert!(
            by_tokens.len() < by_chars.len() / 2,
            "{} vs {}",
            by_tokens.len(),
            by_chars.len()
        );
        assert!(by_tokens.iter().all(|c| estimate_tokens(&c.text) <= 120));
    }
}
