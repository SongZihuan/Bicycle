//! Protocol and schema versions.
//!
//! The wire protocol is versioned with a single integer. Both ends send
//! their version during `Hello`; a mismatch is a fatal handshake error.
//! Bump on any breaking change (removed/renamed fields, changed semantics).

/// Current wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Model manifest schema version accepted by this build.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
