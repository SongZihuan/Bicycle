//! Unit tests extracted from `src/` module `kb::service`.
//! Source module: `kb::service`

use bicycle_router::kb::service::cited_indexes;
use bicycle_router::kb::service::rag_messages;
use bicycle_router::kb::service::select_citations;
use bicycle_router::kb::store::KbChunkHit;

fn hit(index: i64, name: &str) -> KbChunkHit {
    KbChunkHit {
        chunk_id: index,
        document_id: format!("doc_{index}"),
        document_name: name.to_owned(),
        chunk_index: index,
        text: format!("chunk {index}"),
        score: 0.5,
    }
}

#[test]
fn citation_markers_are_parsed() {
    let hits = vec![hit(1, "a.md"), hit(2, "b.md"), hit(3, "c.md")];
    let citations = select_citations("结论如下 [2]。另见 [1][2]，[99] 不存在。", &hits);
    assert_eq!(
        citations.iter().map(|c| c.index).collect::<Vec<_>>(),
        vec![1, 2]
    );

    // No marker at all: every retrieved source is returned.
    assert_eq!(select_citations("没有标注", &hits).len(), 3);
    // Malformed brackets are ignored.
    assert!(cited_indexes("[abc] [] [1234567890123]").is_empty());
}

#[test]
fn rag_prompt_numbers_sources() {
    let hits = vec![hit(1, "a.md"), hit(2, "b.md")];
    let messages = rag_messages("问题", &hits, Some("更简洁"));
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "system");
    assert!(messages[0].content.contains("[1] 来源：a.md"));
    assert!(messages[0].content.contains("[2] 来源：b.md"));
    assert!(messages[0].content.contains("更简洁"));
    assert_eq!(messages[1].content, "问题");
}
