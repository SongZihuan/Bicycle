
use bicycle_protocol::error::*;

#[test]
fn retryable_codes() {
    assert!(ErrorCode::ModelSwitching.is_retryable());
    assert!(ErrorCode::SyncFailed.is_retryable());
    assert!(!ErrorCode::Unauthorized.is_retryable());
    assert!(!ErrorCode::Cancelled.is_retryable());
    assert!(!ErrorCode::ContextOverflow.is_retryable());
    assert!(!ErrorCode::Protocol.is_retryable());
}

#[test]
fn display_includes_code_and_message() {
    let err = ProtocolError::new(ErrorCode::QueueFull, "queue depth 8");
    assert_eq!(err.to_string(), "queue_full: queue depth 8");
}
