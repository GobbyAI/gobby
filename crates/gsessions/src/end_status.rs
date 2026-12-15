//! The status write of an accepted session end, scoped to the admitted machine and project.
//! Nothing calls it yet.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use crate::hook_rows::HookMutationScope;
use crate::model::SessionRow;
use crate::mutate::StatusSink;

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

/// Red stub: answers `NotFoundInScope` and writes nothing.
pub async fn end_session_status_in(
    transaction: &Transaction<'_>,
    session_id: Uuid,
    scope: HookMutationScope,
    disposition: EndDisposition,
    sink: StatusSink,
) -> Result<EndStatusOutcome, DomainError> {
    let _ = (transaction, session_id, scope, disposition, sink);
    Ok(EndStatusOutcome::NotFoundInScope)
}
