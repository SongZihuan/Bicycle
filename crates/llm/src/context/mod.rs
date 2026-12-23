//! Context engineering for small models.
//!
//! Three cooperating pieces:
//!
//! - [`budget`]: conservative token estimation and a hard prompt budget;
//! - [`chunk`]: line-addressable splitting of long text and files;
//! - [`manager`] + [`observation`]: a ranked working set with an off-context
//!   store for full tool outputs.

pub mod budget;
pub mod chunk;
pub mod manager;
pub mod observation;

pub use budget::{ContextBudget, estimate_messages_tokens, estimate_tokens, truncate_to_tokens};
pub use chunk::{TextChunk, split_text};
pub use manager::{ContextManager, PreparedContext, Segment, SegmentKind};
pub use observation::{Observation, ObservationStore};
