//! Escalation and de-escalation by a verified session through the MCP tools
//! (`src/gobby/mcp_proxy/tools/tasks/_lifecycle_status.py:140-345`).
//!
//! Python runs the prior owner's release and the session link best-effort after its transition
//! commits; here they share its transaction, so a failure refuses the whole call.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{DedicatedSession, Pool, Transaction};
use gobby_core::session_variables::SessionVariableTransfer;
use uuid::Uuid;

use super::{
    ClaimedTransition, LinkRefusal, has_link_delegation, holds_claim_grant, insert_session_task,
    release_locked, release_projection,
};
use crate::model::isoformat;
use crate::query::projected_state;
use crate::write::{WriteError, column, transitions};

/// `f"#{task.seq_num}" if task.seq_num else task.id`.
fn reference(task_id: &str, seq: Option<i32>) -> String {
    seq.filter(|seq| *seq != 0)
        .map_or_else(|| task_id.to_owned(), |seq| format!("#{seq}"))
}

/// An escalation or de-escalation of one task by a verified session.
pub(crate) struct TaskEscalation<'a> {
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub caller: Uuid,
    pub reason: &'a str,
    pub current_machine: Uuid,
}

/// What Python tells the parent session of the task's live agent run once the transition
/// commits (`tasks/_notifications.py:17-75`): the projected state, the task's `#N` (its id
/// without one) and, for an escalation, the event id derived from the stored `escalated_at`
/// (`_escalation_coordinator.py:18-21`).
pub(crate) struct ParentNotice {
    pub state: String,
    pub reference: String,
    pub event_id: Option<String>,
}

pub(crate) enum EscalationOutcome {
    /// The transition committed; the parent session of the task's live run is told.
    Applied(ParentNotice),
    /// The owner's claim on an already escalated task was released; the escalation is kept.
    ClaimReleased,
    /// Another session holds the claim and the caller has no authority over it.
    ClaimConflict { owner: Uuid, seq: Option<i32> },
    /// The task's projected state refuses the transition.
    State { state: String, seq: Option<i32> },
}

/// The task row, locked, with what the authority and state checks read.
struct Locked {
    owner: Option<Uuid>,
    seq: Option<i32>,
    state: String,
    creator: Option<Uuid>,
    delegator: Option<Uuid>,
}

/// Take the transition lock, then the task row, then the rows a release or link references,
/// all before any grant read's SHARE locks (see [`ClaimedTransition`]).
async fn lock_task(
    tx: &Transaction<'_>,
    escalation: &TaskEscalation<'_>,
    releases_owner: bool,
) -> Result<Locked, LinkRefusal> {
    tx.acquire_lock(&ClaimedTransition).await?;
    let Some(row) = tx
        .query_opt(
            &format!(
                "SELECT t.claimed_by_session_id, t.seq_num, ({}), t.created_in_session_id,
                        t.delegated_by_session_id
                 FROM tasks t WHERE t.id = $1 FOR UPDATE OF t",
                projected_state()
            ),
            &[&escalation.task_id],
        )
        .await?
    else {
        return Err(WriteError::NotFound(escalation.task_id.to_string()).into());
    };
    let locked = Locked {
        owner: column(&row, 0)?,
        seq: column(&row, 1)?,
        state: column(&row, 2)?,
        creator: column(&row, 3)?,
        delegator: column(&row, 4)?,
    };
    let owner = locked.owner.filter(|_| releases_owner);
    if let Some(owner) = owner {
        tx.acquire_lock(&SessionVariableTransfer::new([owner]))
            .await?;
    }
    let sessions: Vec<Uuid> = [Some(escalation.caller), locked.owner]
        .into_iter()
        .flatten()
        .collect();
    tx.query(
        "SELECT 1 FROM sessions WHERE id = ANY($1) ORDER BY id FOR SHARE",
        &[&sessions],
    )
    .await?;
    if let Some(owner) = owner {
        // Python's handoff writers lock this row FOR UPDATE without the transfer lock
        // (src/gobby/sessions/handoff.py:491, 515, 679, 755, 800).
        tx.query(
            "SELECT 1 FROM session_variables WHERE session_id = $1 FOR UPDATE",
            &[&owner],
        )
        .await?;
    }
    Ok(locked)
}

/// `require_claim_authority` (`tasks/_authorization.py:87-136`): the owner, a session in the
/// task's live delegation, or a local root caller holding the `manage_task_claims` grant.
async fn require_claim_authority(
    tx: &Transaction<'_>,
    escalation: &TaskEscalation<'_>,
    locked: &Locked,
) -> Result<(), LinkRefusal> {
    if let Some(owner) = locked.owner.filter(|owner| *owner != escalation.caller)
        && !has_link_delegation(tx, escalation.task_id, escalation.caller, owner).await?
        && !holds_claim_grant(
            tx,
            escalation.project_id,
            escalation.caller,
            escalation.current_machine,
        )
        .await
    {
        return Err(LinkRefusal::Claim {
            owner,
            seq: locked.seq,
        });
    }
    Ok(())
}

/// Escalate in Python's order: claim authority, the projected state, then the escalation, the
/// prior owner's release and the caller's 'escalated' link. An escalated task its owner still
/// claims has that claim released and keeps its escalation (#23204).
pub(crate) async fn escalate_claimed(
    pool: &Pool,
    escalation: &TaskEscalation<'_>,
) -> Result<EscalationOutcome, WriteError> {
    let task_id = escalation.task_id.to_string();
    finish(
        pool.transaction(None, async |tx| {
            let locked = lock_task(tx, escalation, true).await?;
            require_claim_authority(tx, escalation, &locked).await?;
            let outcome = match (locked.state.as_str(), locked.owner) {
                ("closed", _) | ("escalated", None) => {
                    return Ok(EscalationOutcome::State {
                        state: locked.state,
                        seq: locked.seq,
                    });
                }
                ("escalated", owner @ Some(_)) => {
                    release_locked(tx, &task_id, owner).await?;
                    EscalationOutcome::ClaimReleased
                }
                (_, owner) => {
                    transitions::escalate_in(tx, &task_id, escalation.reason, None).await?;
                    if let Some(owner) = owner {
                        release_projection(tx, owner, &[&task_id]).await?;
                    }
                    EscalationOutcome::Applied(
                        escalated_notice(tx, escalation.task_id, locked.seq).await?,
                    )
                }
            };
            insert_session_task(tx, escalation.caller, escalation.task_id, "escalated").await?;
            Ok(outcome)
        })
        .await,
    )
}

/// The parent's notice of an escalation stored in `tx`.
async fn escalated_notice(
    tx: &Transaction<'_>,
    task: Uuid,
    seq: Option<i32>,
) -> Result<ParentNotice, WriteError> {
    // An escalated row may lack its time, which then names no event.
    let escalated_at: Option<DateTime<Utc>> = column(
        &tx.query_one("SELECT escalated_at FROM tasks WHERE id = $1", &[&task])
            .await?,
        0,
    )?;
    Ok(ParentNotice {
        state: "escalated".into(),
        reference: reference(&task.to_string(), seq),
        event_id: escalated_at.map(|at| format!("task-escalated:{task}:{}", isoformat(at))),
    })
}

/// Escalates a conflicting landing's task on the session that holds the landing lock
/// (`_escalate`, `src/gobby/tasks/land_commit.py:475-490`, with `coordinate_task_escalation`).
/// The landing's own admission stands in for claim authority. An earlier escalation is kept.
/// `None`: the task is closed, so nothing was written.
pub(crate) async fn escalate_landing(
    pool: &Pool,
    session: &mut DedicatedSession,
    escalation: &TaskEscalation<'_>,
) -> Result<Option<ParentNotice>, WriteError> {
    let task_id = escalation.task_id.to_string();
    let result = pool
        .fenced_transaction_on(session, async |tx| {
            let locked = lock_task(tx, escalation, true).await?;
            match locked.state.as_str() {
                "closed" => return Ok(None),
                "escalated" => {}
                _ => transitions::escalate_in(tx, &task_id, escalation.reason, None).await?,
            }
            if let Some(owner) = locked.owner {
                release_projection(tx, owner, &[&task_id]).await?;
            }
            let notice = escalated_notice(tx, escalation.task_id, locked.seq).await?;
            insert_session_task(tx, escalation.caller, escalation.task_id, "escalated").await?;
            Ok(Some(notice))
        })
        .await;
    result.map_err(|refusal| match refusal {
        LinkRefusal::Write(error) => error,
        // No claim is judged here.
        LinkRefusal::Claim { owner, .. } => WriteError::AlreadyClaimed {
            task_id,
            claimed_by: owner.to_string(),
        },
    })
}

/// De-escalate in Python's order: claim authority unless the caller created or delegated the
/// task, the projected state, then the de-escalation and the caller's 'de_escalated' link.
/// The claim is kept, so no session variables are written.
pub(crate) async fn de_escalate_claimed(
    pool: &Pool,
    escalation: &TaskEscalation<'_>,
) -> Result<EscalationOutcome, WriteError> {
    let task_id = escalation.task_id.to_string();
    finish(
        pool.transaction(None, async |tx| {
            let locked = lock_task(tx, escalation, false).await?;
            if ![locked.creator, locked.delegator].contains(&Some(escalation.caller)) {
                require_claim_authority(tx, escalation, &locked).await?;
            }
            if locked.state != "escalated" {
                return Ok(EscalationOutcome::State {
                    state: locked.state,
                    seq: locked.seq,
                });
            }
            transitions::de_escalate_in(tx, &task_id, escalation.reason).await?;
            insert_session_task(tx, escalation.caller, escalation.task_id, "de_escalated").await?;
            // `projected_task_state(updated)`: the state triggers have run on the update.
            let state: String = column(
                &tx.query_one(
                    &format!(
                        "SELECT ({}) FROM tasks t WHERE t.id = $1",
                        projected_state()
                    ),
                    &[&escalation.task_id],
                )
                .await?,
                0,
            )?;
            Ok(EscalationOutcome::Applied(ParentNotice {
                state,
                reference: reference(&task_id, locked.seq),
                event_id: None,
            }))
        })
        .await,
    )
}

/// A claim refusal rolls back before it is answered.
fn finish(result: Result<EscalationOutcome, LinkRefusal>) -> Result<EscalationOutcome, WriteError> {
    match result {
        Ok(outcome) => Ok(outcome),
        Err(LinkRefusal::Claim { owner, seq }) => {
            Ok(EscalationOutcome::ClaimConflict { owner, seq })
        }
        Err(LinkRefusal::Write(error)) => Err(error),
    }
}
