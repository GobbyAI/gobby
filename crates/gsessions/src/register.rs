use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use crate::model::SessionRow;

pub struct Registration<'a> {
    pub external_id: &'a str,
    pub source: &'a str,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub transcript_path: Option<&'a str>,
    pub git_branch: Option<&'a str>,
    pub parent_session_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub agent_depth: i32,
    pub sandbox_enabled: Option<bool>,
    pub sandbox_policy_hash: Option<&'a str>,
}

/// Register a resolved session in the caller's transaction.
///
/// HTTP and MCP resolve their own caller and project rules before reaching this
/// storage interface. A caller creating a sandboxed child can supply its policy hash.
pub async fn register_session_in(
    _transaction: &Transaction<'_>,
    _registration: &Registration<'_>,
) -> Result<SessionRow, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Session registration is unavailable",
    ))
}
