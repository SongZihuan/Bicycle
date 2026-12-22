//! Unit tests extracted from `src/` module `conversations::service`.
//! Source module: `conversations::service`

use bicycle_router::conversations::service::*;

#[tokio::test]
async fn session_locks_are_single_flight() {
    let runtimes = SessionRuntimes::default();
    let first = runtimes.try_lock("s1").await.expect("first lock");
    assert!(
        runtimes.try_lock("s1").await.is_none(),
        "one generation per session"
    );
    assert!(
        runtimes.try_lock("s2").await.is_some(),
        "sessions are independent"
    );
    drop(first);
    assert!(
        runtimes.try_lock("s1").await.is_some(),
        "released after the guard drops"
    );
}
