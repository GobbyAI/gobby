//! Python's `require_claim_authority` (`tasks/_authorization.py:87-136`), checked inside the
//! caller's write transaction under the task's row lock. Its team-label exemption, used only by
//! label additions, is not part of this rule.
//!
//! A refusal must roll the caller's transaction back: the grant read takes NOWAIT locks, and a
//! failed one leaves the transaction aborted.

use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use super::{ClaimedTransition, WriteError, column, has_link_delegation, holds_claim_grant};

/// Why the caller may not mutate a task another session claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimAuthorityRefusal {
    /// The task is claimed and the call has no session (`SESSION_REQUIRED`).
    SessionRequired { owner: Uuid },
    /// Another session claims the task and the caller has no delegation or grant over it
    /// (`TASK_CLAIM_CONFLICT`).
    ClaimedByOther { owner: Uuid },
}

/// Lock the task FOR UPDATE, in any project as Python's UUID lookup finds it, and admit the
/// caller as Python does: an unclaimed task, the claiming session, a pending or running agent
/// run on the task linking caller and owner in either direction, or a local root caller whose
/// installed definition grants `manage_task_claims` in the caller's project `project_id`. A
/// claim is read whatever the task's state, as Python's `get_claimed_session_id` reads it. A
/// missing task is [`WriteError::NotFound`].
///
/// [`ClaimedTransition`] is taken first: the grant read may hold `session_variables` SHARE, and
/// the claim transitions that write that table serialize on it. It must therefore be the first
/// lock of the caller's transaction, or an earlier one already held.
pub(crate) async fn require_claim_authority_locked(
    tx: &Transaction<'_>,
    project_id: Uuid,
    task_id: Uuid,
    caller: Option<Uuid>,
    current_machine: Uuid,
) -> Result<Result<(), ClaimAuthorityRefusal>, WriteError> {
    tx.acquire_lock(&ClaimedTransition).await?;
    let Some(row) = tx
        .query_opt(
            "SELECT claimed_by_session_id FROM tasks WHERE id = $1 FOR UPDATE",
            &[&task_id],
        )
        .await?
    else {
        return Err(WriteError::NotFound(task_id.to_string()));
    };
    let Some(owner) = column::<Option<Uuid>>(&row, 0)? else {
        return Ok(Ok(()));
    };
    let Some(caller) = caller else {
        return Ok(Err(ClaimAuthorityRefusal::SessionRequired { owner }));
    };
    if caller == owner
        || has_link_delegation(tx, task_id, caller, owner).await?
        || holds_claim_grant(tx, project_id, caller, current_machine).await
    {
        return Ok(Ok(()));
    }
    Ok(Err(ClaimAuthorityRefusal::ClaimedByOther { owner }))
}
