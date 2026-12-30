//! The status write of an accepted session end, scoped to the admitted machine and project.
//! Nothing calls it yet.

use chrono::Utc;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use uuid::Uuid;

use crate::events::StatusEffects;
use crate::hook_rows::HookMutationScope;
use crate::model::SessionRow;
use crate::mutate::{StatusSink, dispatch_after_commit, status_transition, validate_transition};
use crate::store::{RowLock, SessionSelector, session_row, session_rows};

/// What the accepted end event says about the session's exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndDisposition {
    /// A compaction exit: the session waits for its successor.
    Compact,
    /// An idle exit: a web chat goes idle or keeps `paused` or `interrupted`; any other
    /// session expires.
    Idle,
    /// Any other accepted end: the session expires.
    Ordinary,
    /// A clear whose spawned owner was verified stopped: the session expires even while it
    /// awaits a successor.
    SpawnedClear,
}

/// The answer of [`end_session_status_in`].
#[derive(Debug)]
pub enum EndStatusOutcome {
    /// The status changed; the reloaded row.
    Applied(SessionRow),
    /// The status was rewritten unchanged; the reloaded row.
    Unchanged(SessionRow),
    /// The row is `expired` or `deleted`; nothing was written.
    AlreadyTerminal,
    /// The row awaits its successor, whose bind ends it; nothing was written.
    AwaitingHandoff,
    /// No row with this id has the scope's machine and project, or the row has no status;
    /// nothing was written.
    NotFoundInScope,
}

fn unwritten(error: TransactionError) -> DomainError {
    if error.timed_out() {
        DomainError::new(
            DomainErrorClass::Unavailable,
            "the session status write timed out",
        )
    } else {
        DomainError::internal(error)
    }
}

/// Writes the end status of `session_id` in the caller's transaction, under its variable
/// lock and then its row lock, and only while the row has `scope`'s machine and project. The
/// status is chosen from `disposition` and the locked row. The contested expiry marker is left as it is, as in
/// Python. The status effects go to `sink` after the transaction commits. A lock or statement
/// that timed out is [`DomainErrorClass::Unavailable`].
pub async fn end_session_status_in(
    transaction: &Transaction<'_>,
    session_id: Uuid,
    scope: HookMutationScope,
    disposition: EndDisposition,
    sink: StatusSink,
) -> Result<EndStatusOutcome, DomainError> {
    // A completed session can go back to waiting here, and every revive takes this lock first.
    transaction
        .acquire_lock(&SessionVariableMutation { session_id })
        .await
        .map_err(unwritten)?;
    end_session_status_locked_in(transaction, session_id, scope, disposition, sink)
        .await
        .map_err(|error| match error {
            EndStatusError::Transition(error) => error,
            EndStatusError::Transaction(error) => unwritten(error),
        })
}

#[derive(Debug, thiserror::Error)]
pub enum EndStatusError {
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    #[error(transparent)]
    Transition(#[from] DomainError),
}

/// Write an end after the caller has acquired the session's variable lock.
pub async fn end_session_status_locked_in(
    transaction: &Transaction<'_>,
    session_id: Uuid,
    scope: HookMutationScope,
    disposition: EndDisposition,
    sink: StatusSink,
) -> Result<EndStatusOutcome, EndStatusError> {
    let current = session_rows(
        transaction,
        SessionSelector::SessionIds(&[session_id]),
        RowLock::ForUpdate,
    )
    .await?
    .pop();
    let Some(current) = current.filter(|row| scope.matches(row)) else {
        return Ok(EndStatusOutcome::NotFoundInScope);
    };
    let Some(previous) = current.status.as_deref() else {
        return Ok(EndStatusOutcome::NotFoundInScope);
    };
    if matches!(previous, "expired" | "deleted") {
        return Ok(EndStatusOutcome::AlreadyTerminal);
    }
    if previous == "awaiting_handoff"
        && matches!(disposition, EndDisposition::Ordinary | EndDisposition::Idle)
    {
        return Ok(EndStatusOutcome::AwaitingHandoff);
    }
    let status = match disposition {
        EndDisposition::Compact => "awaiting_handoff",
        EndDisposition::Idle if current.session_type == "web_chat" => match previous {
            "paused" | "interrupted" => previous,
            _ => "idle",
        },
        EndDisposition::Idle | EndDisposition::Ordinary | EndDisposition::SpawnedClear => "expired",
    };
    validate_transition(Some(previous), status)?;
    let changed = previous != status;
    let now = Utc::now();
    transaction
        .execute(
            "UPDATE sessions SET status = $2, updated_at = $3 WHERE id = $1",
            &[&session_id, &status, &now],
        )
        .await?;
    let Some(row) = session_row(transaction, session_id).await? else {
        return Ok(EndStatusOutcome::NotFoundInScope);
    };
    dispatch_after_commit(
        transaction,
        sink,
        StatusEffects {
            session_id,
            project_id: row.project_id,
            event: if status == "expired" {
                "session_expired"
            } else {
                "session_updated"
            },
            transition: changed.then(|| status_transition(&row, status, now)),
        },
    );
    Ok(if changed {
        EndStatusOutcome::Applied(row)
    } else {
        EndStatusOutcome::Unchanged(row)
    })
}
