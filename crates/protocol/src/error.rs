//! Structured error codes shared across the wire.

use std::fmt;

/// Error codes carried by the wire protocol.
///
/// The numeric mapping lives in the `.proto` enum `ErrorCode`; keep both in
/// sync when adding variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    Unauthorized,
    ModelNotPresent,
    ModelSwitching,
    OutOfMemory,
    QueueFull,
    Cancelled,
    ThermalLimit,
    BatteryLow,
    Internal,
    ContextOverflow,
    Protocol,
    SyncFailed,
}

impl ErrorCode {
    /// Stable snake_case identifier (also used in logs and UI).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::ModelNotPresent => "model_not_present",
            Self::ModelSwitching => "model_switching",
            Self::OutOfMemory => "out_of_memory",
            Self::QueueFull => "queue_full",
            Self::Cancelled => "cancelled",
            Self::ThermalLimit => "thermal_limit",
            Self::BatteryLow => "battery_low",
            Self::Internal => "internal",
            Self::ContextOverflow => "context_overflow",
            Self::Protocol => "protocol",
            Self::SyncFailed => "sync_failed",
        }
    }

    /// Whether retrying the same request later may succeed.
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::ModelSwitching
                | Self::OutOfMemory
                | Self::QueueFull
                | Self::ThermalLimit
                | Self::BatteryLow
                | Self::SyncFailed
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An error with a machine-readable code and a human-readable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
}

impl ProtocolError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProtocolError {}

#[cfg(test)]
mod tests {
    use super::*;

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
}
