//! Unit tests extracted from `src/` module `kb::chunk`.
//! Source module: `kb::chunk`

use bicycle_router::kb::chunk::*;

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
