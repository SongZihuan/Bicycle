//! Unit tests extracted from `src/` module `kb::store`.
//! Source module: `kb::store`

use bicycle_router::kb::score::normalize;
use bicycle_router::kb::store::EXACT_PHRASE_BONUS;
use bicycle_router::kb::store::*;
use sqlx::Row;

#[tokio::test]
async fn documents_are_stored_and_ranked() {
    let store = KbStore::open_in_memory().await.unwrap();
    let collection = store
        .create_collection("手册", "embed-model")
        .await
        .unwrap();

    let mut near = vec![1.0, 0.0, 0.0];
    normalize(&mut near);
    let mut far = vec![0.0, 1.0, 0.0];
    normalize(&mut far);
    store
        .add_document(
            &collection.id,
            "a.md",
            &[
                ("关于自行车".to_owned(), near.clone()),
                ("关于汽车".to_owned(), far),
            ],
        )
        .await
        .unwrap();

    let hits = store
        .search(&collection.id, "关于自行车", &near, 2)
        .await
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].text, "关于自行车");
    assert!(hits[0].score > hits[1].score);
    assert!(hits[0].score <= 1.0 + EXACT_PHRASE_BONUS);

    // The console can inspect what was stored, in chunk order.
    let document_id = hits[0].document_id.clone();
    let chunks = store.list_chunks(&document_id, 10, 0).await.unwrap();
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<Vec<_>>(),
        vec!["关于自行车", "关于汽车"]
    );
    assert_eq!(chunks[0].chunk_index, 0);
    assert_eq!(chunks[0].dims, 3);
    assert_eq!(
        store.list_chunks(&document_id, 1, 1).await.unwrap()[0].text,
        "关于汽车"
    );

    // Deleting the collection cascades to documents and chunks.
    assert!(store.delete_collection(&collection.id).await.unwrap());
    assert!(
        store
            .search(&collection.id, "关于自行车", &near, 2)
            .await
            .unwrap()
            .is_empty()
    );
}
