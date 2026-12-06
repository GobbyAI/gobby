//! The project task-protection policy (src/gobby/tasks/lifecycle_access.py:60-93,
//! src/gobby/config/tasks.py:146-172).
//!
//! A checkout-free project evaluates the default policy with no file read; a
//! project with a checkout reads `task_protection_policy` from its primary
//! checkout's project metadata under the shared metadata guard.

use std::fmt;

use gobby_core::postgres_pool::Pool;

use crate::write::WriteError;

/// Which predicate refused, and on which task of the chain. `subject` is
/// `task #N` for the task itself and `ancestor task #N` for an ancestor, as
/// Python words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtectionRefusal {
    ForeignClaim {
        subject: String,
        owner: String,
    },
    ProtectedLabels {
        subject: String,
        labels: Vec<String>,
    },
    SubtreeRoot {
        subject: String,
    },
}

impl fmt::Display for ProtectionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignClaim { subject, owner } => {
                write!(f, "{subject} is claimed by session '{owner}'")
            }
            Self::ProtectedLabels { subject, labels } => {
                write!(f, "{subject} has protected labels: {}", labels.join(", "))
            }
            Self::SubtreeRoot { subject } => write!(f, "{subject} is a protected subtree root"),
        }
    }
}

/// Evaluate the protection policy for `task_id` and each of its ancestors, each
/// against its own project's policy, for a caller bound by protections.
/// `Ok(None)` admits the mutation. A policy that cannot be read refuses with
/// `WriteError::PolicyUnavailable`.
pub async fn protection_refusal(
    _pool: &Pool,
    _task_id: &str,
    _caller_session_id: &str,
    _machine_id: &str,
) -> Result<Option<ProtectionRefusal>, WriteError> {
    Err(WriteError::NotImplemented("protection_refusal"))
}
