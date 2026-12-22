//! Unit tests extracted from `src/` module `inference::chat`.
//! Source module: `inference::chat`

use bicycle_protocol::v1::GenEvent;
use bicycle_protocol::v1::GenStarted;
use bicycle_protocol::v1::Token;
use bicycle_protocol::v1::WorkerMessage;
use bicycle_protocol::v1::{ChatMessage, ErrorCode, RequestError, gen_event, worker_message};
use bicycle_router::inference::chat::trim_oldest;
use bicycle_router::inference::chat::wait_for_first_frame;
use bicycle_router::inference::chat::*;
use bicycle_router::{
    control::worker_link::Generation,
    conversations::store::{MessageStatus, SessionStore},
};
use std::sync::Arc;

fn started() -> WorkerMessage {
    WorkerMessage::event(
        "r",
        1,
        worker_message::Body::GenEvent(GenEvent {
            event: Some(gen_event::Event::Started(GenStarted {
                model_id: "m".into(),
                prompt_tokens: 2,
                kv_reused: false,
            })),
        }),
    )
}

fn token() -> WorkerMessage {
    WorkerMessage::event(
        "r",
        2,
        worker_message::Body::GenEvent(GenEvent {
            event: Some(gen_event::Event::Token(Token {
                token_id: 1,
                text: "hi".into(),
            })),
        }),
    )
}

fn error(retryable: bool) -> WorkerMessage {
    WorkerMessage::event(
        "r",
        2,
        worker_message::Body::GenEvent(GenEvent {
            event: Some(gen_event::Event::Error(RequestError {
                code: ErrorCode::Internal as i32,
                message: "boom".into(),
                retryable,
            })),
        }),
    )
}

fn overflow() -> WorkerMessage {
    WorkerMessage::event(
        "r",
        2,
        worker_message::Body::GenEvent(GenEvent {
            event: Some(gen_event::Event::Error(RequestError {
                code: ErrorCode::ContextOverflow as i32,
                message: "context overflow".into(),
                retryable: false,
            })),
        }),
    )
}

#[tokio::test]
async fn context_overflow_is_reported_for_trimming() {
    let mut generation = Generation::test(vec![started(), overflow()]);
    match wait_for_first_frame(&mut generation, 1).await {
        Err(ChatError::Worker { code, .. }) => {
            assert_eq!(code, ErrorCode::ContextOverflow as i32);
        }
        other => panic!("expected a context overflow, got {other:?}"),
    }
}

#[test]
fn trimming_keeps_system_and_the_latest_message() {
    let mut messages: Vec<ChatMessage> = [
        ("system", "sys"),
        ("user", "u1"),
        ("assistant", "a1"),
        ("user", "u2"),
        ("assistant", "a2"),
        ("user", "u3"),
    ]
    .into_iter()
    .map(|(role, content)| ChatMessage {
        role: role.into(),
        content: content.into(),
    })
    .collect();

    assert!(trim_oldest(&mut messages));
    assert_eq!(messages[0].content, "sys");
    assert_eq!(messages.last().unwrap().content, "u3");

    while trim_oldest(&mut messages) {}
    assert_eq!(messages.len(), 2, "system + newest");
    assert_eq!(messages[1].content, "u3");
}

#[tokio::test]
async fn retryable_error_before_first_token_is_reported() {
    let mut generation = Generation::test(vec![started(), error(true)]);
    let err = wait_for_first_frame(&mut generation, 1).await.unwrap_err();
    assert!(matches!(err, ChatError::Worker { .. }));
}

#[tokio::test]
async fn fatal_error_is_passed_to_the_caller() {
    let mut generation = Generation::test(vec![error(false)]);
    wait_for_first_frame(&mut generation, 1).await.unwrap();
    assert!(matches!(
        generation.next().await.unwrap().body,
        Some(worker_message::Body::GenEvent(_))
    ));
}

#[tokio::test]
async fn peeked_frames_are_put_back() {
    let mut generation = Generation::test(vec![started(), token()]);
    wait_for_first_frame(&mut generation, 1).await.unwrap();
    for _ in 0..2 {
        assert!(matches!(
            generation.next().await.unwrap().body,
            Some(worker_message::Body::GenEvent(_))
        ));
    }
    assert!(generation.next().await.is_none());
}

#[tokio::test]
async fn recorder_persists_a_partial_reply_once() {
    let sessions = Arc::new(SessionStore::open_in_memory().await.unwrap());
    let mut recorder = TurnRecorder::new(
        sessions.clone(),
        "s1".into(),
        "m".into(),
        "phone-1".into(),
        Some("hi".into()),
    );
    assert!(recorder.begin().await.is_some());
    let id = recorder
        .finish("Hel", MessageStatus::Partial, "cancelled", None, None)
        .await;
    assert!(id.is_some());

    let messages = sessions.messages("s1").await.unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].status, MessageStatus::Partial);
    assert_eq!(messages[1].device_id.as_deref(), Some("phone-1"));

    // A later terminal event for the same turn is ignored.
    recorder
        .finish("Hello", MessageStatus::Complete, "stop", None, None)
        .await;
    assert_eq!(sessions.messages("s1").await.unwrap().len(), 2);
}
