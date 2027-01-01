//! `claim_task`'s claim for the calling session, and the HTTP route's for a named one: who may
//! take it, and the edits the session made before it (src/gobby/mcp_proxy/tools/tasks/_lifecycle_claim.py:116-189,
//! src/gobby/workflows/state_manager.py:576-600).

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::SessionVariableTransfer;
use serde_json::Value;
use uuid::Uuid;

use super::super::WriteError;
use super::super::claim_transfer::CheckoutProbe;
use super::super::claim_transfer::edit_adoption::{Observed, adopt, observe};
use super::{
    AgentTaskClaimMutation, Claim, ClaimMode, ClaimPath, claim_locked, has_link_delegation,
    lock_open_task, require_active_claimant,
};

/// A claim of `task` by the verified `session` in its own `project`.
pub(crate) struct SessionClaim {
    pub(crate) task: Uuid,
    pub(crate) session: Uuid,
    pub(crate) project: Uuid,
    /// Take the claim from any current owner.
    pub(crate) force: bool,
}

pub(crate) struct SessionClaimed {
    pub(crate) task: Value,
    /// The session already held the task and had it selected.
    pub(crate) already_selected: bool,
}

/// Claim the task and move the session's unchanged pre-claim edits into it, in one transaction.
/// `probe` reads those edits before any lock; the ledger it read is rechecked under the lock.
///
/// The locks come in a claim's order: the claimant's claim lock, the task row, the
/// session-variable lock, the claimant's session row and then the agent run that admits a
/// transfer. Closure and ownership are judged before the edits, as in Python.
pub(crate) async fn claim_for_session(
    pool: &Pool,
    claim: &SessionClaim,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<SessionClaimed, WriteError> {
    let task_id = claim.task.to_string();
    let session_id = claim.session.to_string();
    let observed = observe(pool, Some(claim.session), &task_id, probe).await?;
    pool.transaction(Some(&AgentTaskClaimMutation(&session_id)), async |tx| {
        let prior = lock_open_task(tx, &task_id, Some(claim.project)).await?;
        tx.acquire_lock(&SessionVariableTransfer::new(
            std::iter::once(claim.session).chain(prior),
        ))
        .await?;
        require_active_claimant(tx, claim.session, claim.project).await?;

        let other = prior.filter(|owner| *owner != claim.session);
        let owner = other.map(|owner| owner.to_string());
        let mode = match (other, &owner) {
            _ if claim.force => ClaimMode::Force,
            (Some(other), Some(owner)) => {
                if !has_link_delegation(tx, claim.task, claim.session, other).await? {
                    return Err(WriteError::AlreadyClaimed {
                        task_id: task_id.clone(),
                        claimed_by: owner.clone(),
                    });
                }
                ClaimMode::ExpectedOwner(owner)
            }
            _ => ClaimMode::Guarded,
        };
        let already_selected =
            prior == Some(claim.session) && selected(tx, claim.session, &task_id).await?;

        adopt_observed(tx, claim.session, &task_id, &observed).await?;
        let claimed = Claim {
            task_id: &task_id,
            session_id: &session_id,
            mode,
            path: ClaimPath::Agent,
            handed: false,
        };
        let task = claim_locked(tx, &claimed, claim.session, prior, Some(claim.project)).await?;
        Ok(SessionClaimed {
            task,
            already_selected,
        })
    })
    .await
}

/// The HTTP route's claim of `task_id` for the session its request names, with that session's
/// unchanged pre-claim edits (`claim_task`, src/gobby/storage/tasks/_transitions.py:142-234).
///
/// Unlike [`claim_for_session`] it takes no claim lock and asks nothing of the claimant's
/// status or project, as in Python. Closure and ownership are judged before the edits. Python
/// reads those under its lock; here edits that change while they are read are read once more,
/// and a second change refuses the claim.
pub(crate) async fn claim_over_http(
    pool: &Pool,
    task_id: &str,
    claimant: Uuid,
    force: bool,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Value, WriteError> {
    match try_claim_over_http(pool, task_id, claimant, force, probe).await {
        Err(WriteError::PendingEditsChanged) => {
            try_claim_over_http(pool, task_id, claimant, force, probe).await
        }
        answer => answer,
    }
}

async fn try_claim_over_http(
    pool: &Pool,
    task_id: &str,
    claimant: Uuid,
    force: bool,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Value, WriteError> {
    let session_id = claimant.to_string();
    let observed = observe(pool, Some(claimant), task_id, probe).await?;
    pool.transaction(None, async |tx| {
        let prior = lock_open_task(tx, task_id, None).await?;
        tx.acquire_lock(&SessionVariableTransfer::new(
            std::iter::once(claimant).chain(prior),
        ))
        .await?;
        if let Some(owner) = prior.filter(|owner| !force && *owner != claimant) {
            return Err(WriteError::AlreadyClaimed {
                task_id: task_id.to_owned(),
                claimed_by: owner.to_string(),
            });
        }
        adopt_observed(tx, claimant, task_id, &observed).await?;
        let claim = Claim {
            task_id,
            session_id: &session_id,
            mode: if force {
                ClaimMode::Force
            } else {
                ClaimMode::Guarded
            },
            path: ClaimPath::Http,
            handed: false,
        };
        claim_locked(tx, &claim, claimant, prior, None).await
    })
    .await
}

/// Adopt what [`observe`] read into `task_id`, or refuse when the ledger has changed since. Edits
/// it could not read stay pending, and the claim's own check then refuses them.
pub(super) async fn adopt_observed(
    tx: &Transaction<'_>,
    claimant: Uuid,
    task_id: &str,
    observed: &Observed,
) -> Result<(), WriteError> {
    if adopt(tx, claimant, task_id, observed).await? {
        Ok(())
    } else {
        Err(WriteError::PendingEditsChanged)
    }
}

/// Whether the session's edits go to `task_id` (`active_task_id_for_edit`,
/// src/gobby/workflows/task_claim_state.py:299-308).
async fn selected(tx: &Transaction<'_>, session: Uuid, task_id: &str) -> Result<bool, WriteError> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM session_variables
             WHERE session_id = $1 AND variables -> 'active_task_id' = to_jsonb($2::text)
               AND jsonb_typeof(variables -> 'claimed_tasks') = 'object'
               AND variables -> 'claimed_tasks' ? $2::text",
            &[&session, &task_id],
        )
        .await?
        .is_some())
}
