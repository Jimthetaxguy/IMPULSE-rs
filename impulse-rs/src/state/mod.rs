//! Persistence layer — in-memory state with dirty-flag disk sync.
//!
//! Provides [`SharedState`] (an `Arc<RwLock<State>>` wrapper) that tracks sessions,
//! configuration, and history. Writes are deferred via a dirty flag and flushed
//! atomically on sync or drop. Sub-modules handle config key validation,
//! session lifecycle, and storage serialization.

pub mod capability_evidence;
pub mod config;
mod config_keys;
pub mod config_view;
mod governed_task;
mod memory_candidate;
pub mod memory_record;
pub mod persistence;
mod producer_reservation;
pub mod project_identity;
mod role_grant;
pub mod session;
mod stored_state_error;

pub use memory_candidate::MemoryCandidateDecisionError;
pub use memory_record::{MemoryIndexMarker, MemoryLogError, MemoryLogHead};
pub use stored_state_error::StoredStateError;

pub use config::*;
pub use governed_task::*;
pub use persistence::*;
pub use producer_reservation::*;
pub use session::*;

/// Fixtures other modules' tests use to stand up a project with an accepted
/// governed run (and so a pending memory candidate) without re-deriving one.
#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) use super::governed_task::tests::{accept_run, state};
}
