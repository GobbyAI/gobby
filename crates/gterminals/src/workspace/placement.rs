//! Durable identity of a native workspace placement.

use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use crate::repository::{self, RepositoryError, Terminal};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacementAttempt {
    pub pane_id: Uuid,
    pub terminal_id: Uuid,
    pub attempt_id: Uuid,
}

pub async fn insert_pending(
    tx: &Transaction<'_>,
    _attempt: PlacementAttempt,
    terminal: &Terminal,
) -> Result<(), RepositoryError> {
    repository::insert(tx, terminal).await
}
