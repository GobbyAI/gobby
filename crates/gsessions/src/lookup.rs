//! Current-session and active-terminal lookup.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::SessionRow;

#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    #[error("multiple sessions share the canonical identity")]
    AmbiguousCurrent,
    #[error("parent_pid must be a positive integer")]
    InvalidParentPid,
    #[error(transparent)]
    Storage(#[from] TransactionError),
}

pub async fn find_current(
    _tx: &Transaction<'_>,
    _external_id: &str,
    _project_id: Uuid,
    _source: &str,
) -> Result<Option<SessionRow>, LookupError> {
    Ok(None)
}

pub async fn find_by_terminal_context(
    _tx: &Transaction<'_>,
    _project_id: Uuid,
    _parent_pid: &Value,
    _context: Option<&Map<String, Value>>,
) -> Result<Option<SessionRow>, LookupError> {
    Ok(None)
}
