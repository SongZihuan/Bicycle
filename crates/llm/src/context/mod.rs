//! Context engineering for small models.
//!
//! Four cooperating pieces:
//!
//! - [`budget`]: conservative token estimation and a hard prompt budget;
//! - [`chunk`]: line-addressable splitting of long text and files;
//! - [`manager`]: a turn-aligned working set with a session digest and off-context
//!   storage, compacted after each completed turn rather than replayed verbatim;
//! - [`observation`] + [`recall`]: full tool output parking, windowed/keyword
//!   excerpting and pure-Rust lexical recall over evicted history and outputs.

pub mod budget;
pub mod chunk;
pub mod manager;
pub mod observation;
pub mod recall;

pub use budget::{ContextBudget, estimate_messages_tokens, estimate_tokens, truncate_to_tokens};
pub use chunk::{TextChunk, split_text, split_text_by_tokens};
pub use manager::{ContextManager, PreparedContext, Segment, SegmentKind};
pub use observation::{Observation, ObservationStore, observation_excerpt};
pub use recall::{RecallHit, RecallIndex};
