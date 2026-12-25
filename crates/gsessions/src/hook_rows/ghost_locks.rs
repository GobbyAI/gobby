//! Deletes the ghosts of a compacted session without waiting for a lock in its transaction.
//!
//! A message insert checks foreign keys on two session rows, in either order. A full lock
//! blocks that check, so a transaction that waits while it holds one can deadlock with it. The
//! full locks are therefore taken last and never waited for. A ghost in use ends the
//! transaction, and the wait happens in one of its own.

use std::collections::HashSet;
use std::time::Duration;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use serde_json::{Map, Value};
use tokio::time::Instant;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::HookRows;
use super::compact_recovery::{ended, retained};
use crate::model::SessionRow;
use crate::mutate::delete_row_in;
use crate::store::{RowLock, SessionSelector, session_rows};

/// How long a compact start or recovery waits for a ghost in use, unless configured.
pub(super) const DEFAULT_WAIT: Duration = Duration::from_secs(5);
/// One hook can run both, and must answer within its client's 30 seconds.
const LONGEST_WAIT: f64 = 10.0;
const WAIT_KEY: &str = "hooks.compact_ghost_wait_seconds";

/// The first attempt gives up on a ghost in use, to wait for it. The last one keeps it.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Attempt {
    First,
    Last,
}

/// The row that another transaction holds.
pub(super) enum InUse {
    Session(Uuid),
    Variables(Uuid),
}

/// Why an attempt rolled back.
pub(super) enum Halt {
    InUse(InUse),
    /// This ghost has not ended and is kept.
    Conflict(Uuid),
    Failed(DomainError),
}

impl From<TransactionError> for Halt {
    fn from(error: TransactionError) -> Self {
        Self::Failed(DomainError::internal(error))
    }
}

impl From<SessionVariableError> for Halt {
    fn from(error: SessionVariableError) -> Self {
        Self::Failed(DomainError::internal(error))
    }
}

impl InUse {
    /// Waits until the row is free, for `bound` at most. The second attempt finds out which.
    pub(super) async fn wait(self, pool: &Pool, bound: Duration) -> Result<(), DomainError> {
        let (statement, id) = match self {
            Self::Session(id) => ("SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE", id),
            Self::Variables(id) => (
                "SELECT 1 FROM session_variables WHERE session_id = $1 FOR UPDATE",
                id,
            ),
        };
        let waited = pool
            .transaction_until(Instant::now() + bound, None, async |tx| {
                tx.query_opt(statement, &[&id]).await
            })
            .await;
        match waited {
            Ok(_) | Err(TransactionError::DeadlinePassed) => Ok(()),
            Err(TransactionError::Server(error))
                if matches!(
                    error.code(),
                    Some(&SqlState::LOCK_NOT_AVAILABLE | &SqlState::QUERY_CANCELED)
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(DomainError::internal(error)),
        }
    }
}

/// The configured wait. A value that the configuration would refuse keeps the default.
fn configured_wait(values: &Map<String, Value>) -> Duration {
    values
        .get(WAIT_KEY)
        .and_then(Value::as_f64)
        .filter(|seconds| *seconds > 0.0 && *seconds <= LONGEST_WAIT)
        .map_or(DEFAULT_WAIT, Duration::from_secs_f64)
}

impl HookRows<'_> {
    /// Takes the wait for a ghost in use from the active configuration `values`.
    pub fn with_ghost_wait(mut self, values: &Map<String, Value>) -> Self {
        self.ghost_wait = configured_wait(values);
        self
    }

    /// Deletes each ghost that still has no reference and forgets its cached mappings. A
    /// mapping forgotten for a write that rolls back costs one cache miss. Call it after every
    /// other write of `tx`.
    pub(super) async fn delete_free_ghosts(
        &self,
        tx: &Transaction<'_>,
        ghosts: &[SessionRow],
        attempt: Attempt,
    ) -> Result<(), Halt> {
        let mut free = Vec::new();
        for ghost in ghosts {
            let kept = match lock_ghost(tx, ghost.id).await? {
                Some(row) if attempt == Attempt::First => return Err(Halt::InUse(row)),
                Some(_) => true,
                None => retained(tx, ghost.id).await?,
            };
            if !kept {
                free.push(ghost);
            } else if !ended(ghost.status.as_deref()) {
                return Err(Halt::Conflict(ghost.id));
            }
        }
        for ghost in &free {
            delete_row_in(tx, ghost, self.status.clone()).await?;
        }
        if !free.is_empty() {
            let deleted: HashSet<_> = free.iter().map(|ghost| ghost.id).collect();
            self.mappings
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|_, (id, _)| !deleted.contains(id));
        }
        Ok(())
    }
}

/// Locks `id` in full, then its variables, or answers which of the two is in use. The caller
/// holds a weaker lock on the row, so it exists. The order matters: only the session row shows
/// that variables are being inserted, and once it is locked none can be.
async fn lock_ghost(tx: &Transaction<'_>, id: Uuid) -> Result<Option<InUse>, TransactionError> {
    if tx
        .query_opt(
            "SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE SKIP LOCKED",
            &[&id],
        )
        .await?
        .is_none()
    {
        return Ok(Some(InUse::Session(id)));
    }
    let locked = tx
        .query_opt(
            "SELECT 1 FROM session_variables WHERE session_id = $1 FOR UPDATE SKIP LOCKED",
            &[&id],
        )
        .await?
        .is_some();
    let in_use = !locked
        && tx
            .query_opt(
                "SELECT 1 FROM session_variables WHERE session_id = $1",
                &[&id],
            )
            .await?
            .is_some();
    Ok(in_use.then_some(InUse::Variables(id)))
}

/// The rows `ids`, held against every write but open to foreign key checks.
pub(super) async fn rows_held(
    tx: &Transaction<'_>,
    ids: &[Uuid],
) -> Result<Vec<SessionRow>, TransactionError> {
    session_rows(
        tx,
        SessionSelector::SessionIds(ids),
        RowLock::ForNoKeyUpdate,
    )
    .await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_wait_within_its_bounds_replaces_the_default() {
        let wait = |value| configured_wait(&Map::from_iter([(WAIT_KEY.to_owned(), value)]));
        assert_eq!(configured_wait(&Map::new()), DEFAULT_WAIT);
        assert_eq!(wait(json!(0.5)), Duration::from_millis(500));
        assert_eq!(wait(json!(10)), Duration::from_secs(10));
        for refused in [json!(0), json!(-1), json!(10.1), json!("3"), json!(null)] {
            assert_eq!(wait(refused.clone()), DEFAULT_WAIT, "{refused}");
        }
    }
}
