//! Session reference resolution.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum SessionReference {
    Found(Uuid),
    NotFound,
    UnknownProject(String),
    ProjectRequired,
    Ambiguous(Vec<Uuid>),
}

pub async fn resolve_session_ref(
    _tx: &Transaction<'_>,
    _reference: &str,
    _project_id: Option<Uuid>,
) -> Result<SessionReference, TransactionError> {
    Ok(SessionReference::NotFound)
}
