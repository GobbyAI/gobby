//! `release_task_claim` and `hand_off_task_claim` (`tasks/_claim_release.py:102-348`).
//!
//! The caller's authority comes from its own installed definition, as Python's
//! `session_agent_definition` reads it for any session: `manage_task_claims`,
//! `release_own_claim` and the declared `task_claim_scope`. The storage transfer
//! ([`crate::write::claim_transfer`]) reads that authority fenced in each transaction that
//! checks it, including the locked write, and checks it, the named holder and the holder's
//! checkout in Python's order. Neither tool publishes a task event.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::descriptors::*;
use super::{Arguments, pool_failure, raised, recorded, scope, tool, write_failure};
use crate::write::claim_transfer::{
    Authority, CheckoutProbe, ClaimHandOff, ClaimRelease, TransferError, TransferRefusal,
    hand_off_claim_as, release_claim_as,
};

recorded!(ReleaseTaskClaim, RELEASE_TASK_CLAIM_SCHEMA);
recorded!(HandOffTaskClaim, HAND_OFF_TASK_CLAIM_SCHEMA);

pub(super) fn tools(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    probe: Option<Arc<dyn CheckoutProbe>>,
) -> Vec<ToolDefinition> {
    let release_probe = probe.clone();
    vec![
        tool::<ReleaseTaskClaim, _, _>(
            pool,
            "release_task_claim",
            RELEASE_TASK_CLAIM_DESCRIPTION,
            RELEASE_TASK_CLAIM_BRIEF,
            move |pool, context, args| {
                let probe = release_probe.clone();
                async move { release(pool, current_machine, probe, context, args).await }
            },
        ),
        tool::<HandOffTaskClaim, _, _>(
            pool,
            "hand_off_task_claim",
            HAND_OFF_TASK_CLAIM_DESCRIPTION,
            HAND_OFF_TASK_CLAIM_BRIEF,
            move |pool, context, args| {
                let probe = probe.clone();
                async move { hand_off(pool, current_machine, probe, context, args).await }
            },
        ),
    ]
}

/// Which tool answers a refusal; the two word some refusals differently.
#[derive(Clone, Copy)]
enum Transfer {
    Release,
    HandOff,
}

/// The verified session or agent caller's own session and its project. `None`, from any other
/// caller, is Python's missing session; each tool words that answer itself.
pub(super) fn verified_caller(
    context: &ToolContext,
    tool: &str,
) -> Result<Option<(Uuid, String)>, ToolError> {
    let Some(
        ToolCaller::Session {
            session_id,
            project_id,
            ..
        }
        | ToolCaller::Agent {
            session_id,
            project_id,
            ..
        },
    ) = &context.caller
    else {
        return Ok(None);
    };
    if context.session_id.as_deref() != Some(session_id.as_str())
        || context.project_id.as_deref() != Some(project_id.as_str())
    {
        return Err(raised(format!(
            "{tool} requires the verified session and project"
        )));
    }
    let caller = Uuid::parse_str(session_id).map_err(raised)?;
    Ok(Some((caller, project_id.clone())))
}

async fn release(
    pool: Arc<Pool>,
    current_machine: Uuid,
    probe: Option<Arc<dyn CheckoutProbe>>,
    context: ToolContext,
    args: Arguments<ReleaseTaskClaim>,
) -> Result<Value, ToolError> {
    let Some((caller, project)) = verified_caller(&context, "release_task_claim")? else {
        return Ok(refusal(
            Transfer::Release,
            &TransferRefusal::SessionRequired,
        ));
    };
    let reason = args.str("reason").unwrap_or_default().trim();
    if reason.is_empty() {
        return Ok(refusal(Transfer::Release, &TransferRefusal::ReasonRequired));
    }
    let holder_ref = args.str("holder_session_ref").unwrap_or_default();
    let task_ref = args.str("task_id").unwrap_or_default();
    let (holder, task) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let holder = match scope::session_id(&client, &context, holder_ref).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": error})),
        };
        match scope::task_id(&client, &context, task_ref, Some(&project)).await? {
            Ok(id) => (holder, id),
            Err(error) => return Ok(json!({"error": error})),
        }
    };
    let caller_id = caller.to_string();
    let machine = current_machine.to_string();
    let authority = installed(&caller_id, &machine, &project)?;
    let release = ClaimRelease {
        task_id: &task,
        holder: &holder,
        reason,
    };
    match release_claim_as(&pool, authority, &release, probe.as_deref()).await {
        Ok(released) => Ok(json!({
            "task_id": task,
            "released_from_session_id": holder,
            "released_by_session_id": caller_id,
            "reason": reason,
            "event_id": released.event_id,
        })),
        Err(error) => failed(Transfer::Release, error),
    }
}

async fn hand_off(
    pool: Arc<Pool>,
    current_machine: Uuid,
    probe: Option<Arc<dyn CheckoutProbe>>,
    context: ToolContext,
    args: Arguments<HandOffTaskClaim>,
) -> Result<Value, ToolError> {
    let Some((caller, project)) = verified_caller(&context, "hand_off_task_claim")? else {
        return Ok(refusal(
            Transfer::HandOff,
            &TransferRefusal::SessionRequired,
        ));
    };
    let reason = args.str("reason").unwrap_or_default().trim();
    if reason.is_empty() {
        return Ok(refusal(Transfer::HandOff, &TransferRefusal::ReasonRequired));
    }
    let task_ref = args.str("task_id").unwrap_or_default();
    let (task, holder, recipient) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let task = match scope::task_id(&client, &context, task_ref, Some(&project)).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": error})),
        };
        let holder_ref = args.str("holder_session_ref").unwrap_or_default();
        let holder = match scope::session_id(&client, &context, holder_ref).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": error})),
        };
        let recipient_ref = args.str("recipient_session_ref").unwrap_or_default();
        let recipient = match scope::session_id(&client, &context, recipient_ref).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": error})),
        };
        (task, holder, recipient)
    };
    let caller_id = caller.to_string();
    let machine = current_machine.to_string();
    let authority = installed(&caller_id, &machine, &project)?;
    let hand_off = ClaimHandOff {
        task_id: &task,
        holder: &holder,
        recipient: &recipient,
        reason,
    };
    match hand_off_claim_as(&pool, authority, &hand_off, probe.as_deref()).await {
        Ok(handed) => Ok(json!({
            "task_id": task,
            "handed_from_session_id": holder,
            "handed_to_session_id": recipient,
            "handed_by_session_id": caller_id,
            "reason": reason,
            "event_id": handed.event_id,
        })),
        Err(error) => failed(Transfer::HandOff, error),
    }
}

/// The caller's authority, read from its enabled installed definition in its project inside
/// each storage transaction that checks it.
fn installed<'a>(
    session_id: &'a str,
    local_machine_id: &'a str,
    project: &str,
) -> Result<Authority<'a>, ToolError> {
    Ok(Authority::Installed {
        session_id,
        local_machine_id,
        project: Uuid::parse_str(project).map_err(raised)?,
    })
}

fn failed(transfer: Transfer, error: TransferError) -> Result<Value, ToolError> {
    match error {
        TransferError::Refused(refused) => Ok(refusal(transfer, &refused)),
        TransferError::Write(error) => Err(write_failure(error)),
    }
}

/// Python's refusal answer: `error` and `error_code`, with the dirty paths last.
fn refusal(transfer: Transfer, refused: &TransferRefusal) -> Value {
    use TransferRefusal::*;
    let (error, code) = match (refused, transfer) {
        (SessionRequired, _) => ("Session context is required", "session_required"),
        (ReasonRequired, Transfer::Release) => ("A release reason is required", "reason_required"),
        (ReasonRequired, Transfer::HandOff) => ("A hand-off reason is required", "reason_required"),
        (CoordinatorRequired, _) => (
            "Caller lacks authority to release this claim",
            "coordinator_required",
        ),
        (ClaimAuthorityRequired, Transfer::Release) => (
            "Caller lacks authority to release this claim",
            "claim_authority_required",
        ),
        (ClaimAuthorityRequired, Transfer::HandOff) => (
            "Caller lacks authority to hand off this task's claim",
            "claim_authority_required",
        ),
        (ParticipantScope, _) => (
            "The holder and recipient must belong to this project and machine",
            "claim_participant_scope",
        ),
        (TaskNotFound, _) => ("Task not found", "task_not_found"),
        (StaleHolder, _) => (
            "The named holder no longer owns this open task",
            "task_claim_conflict",
        ),
        (SameSeat, _) => ("The recipient already holds the claim", "same_seat"),
        (CheckoutUnresolved, _) => ("Holder checkout is unresolved", "checkout_unresolved"),
        (Uncommitted(_), _) => (
            "Task has uncommitted attributed files",
            "task_has_uncommitted_changes",
        ),
        (RecipientEditsChanged, _) => (
            "The recipient's pending edits changed during the hand-off",
            "recipient_edits_changed",
        ),
        (HolderCheckoutChanged, _) => (
            "The holder's checkout changed while it was checked. No claim changes were saved.",
            "holder_checkout_changed",
        ),
    };
    let mut answer = Map::new();
    answer.insert("error".into(), json!(error));
    answer.insert("error_code".into(), json!(code));
    if let Uncommitted(paths) = refused {
        answer.insert("paths".into(), json!(paths));
    }
    Value::Object(answer)
}
