//! Counts a native subagent bound through an inherited parent TTY (Python
//! `_ensure_bound_grok_native_subagent`, `hooks/event_handlers/_agent.py:110`).
//!
//! The caller keeps the provider-source and native-binding gates; this owner takes the session.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

/// What counting the inherited subagent did to the session's stored variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InheritedTtyCount {
    /// A native subagent was already in flight; nothing was written.
    AlreadyActive,
    /// The counter was adjusted and the flag derived from it.
    Counted {
        subagent_count: i64,
        is_subagent: bool,
    },
}

/// Count one inherited-TTY subagent on `session_id` unless one is already active.
pub async fn count_inherited_tty_subagent(
    _pool: &Pool,
    _session_id: Uuid,
) -> Result<InheritedTtyCount, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Internal,
        "not implemented",
    ))
}
