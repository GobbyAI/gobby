//! `add_label` and `remove_label` for the calling session (`tasks/_lifecycle_labels.py:22-90`).
//!
//! The task resolves as Python's `resolve_task_id_for_mcp` resolves it, then one transaction
//! checks the caller's claim authority, the tool's live-session and security-review rules and,
//! for a removal, storage's removal rule, before the idempotent write
//! ([`labels::change_label`]).

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::descriptors::{
    ADD_LABEL_BRIEF, ADD_LABEL_DESCRIPTION, ADD_LABEL_SCHEMA, REMOVE_LABEL_BRIEF,
    REMOVE_LABEL_DESCRIPTION, REMOVE_LABEL_SCHEMA,
};
use super::update::{caller, caller_project};
use super::{pool_failure, raised, recorded, scope, tool, write_failure};
use crate::write::WriteError;
use crate::write::annotations::{ClaimedWrite, ClaimedWriteError};
use crate::write::labels::{self, LabelRefusal};

recorded!(AddLabel, ADD_LABEL_SCHEMA);
recorded!(RemoveLabel, REMOVE_LABEL_SCHEMA);

/// Python's `SANCTIONED_PATH` (`tasks/_authorization.py:24-26`).
const SANCTIONED_PATH: &str =
    "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.";

pub(super) fn tools(pool: &Arc<Pool>, current_machine: Uuid) -> Vec<ToolDefinition> {
    vec![
        tool::<AddLabel, _, _>(
            pool,
            "add_label",
            ADD_LABEL_DESCRIPTION,
            ADD_LABEL_BRIEF,
            move |pool, context, arguments| async move {
                let (reference, label) = (arguments.str("task_id"), arguments.str("label"));
                change(pool, current_machine, context, reference, label, true).await
            },
        ),
        tool::<RemoveLabel, _, _>(
            pool,
            "remove_label",
            REMOVE_LABEL_DESCRIPTION,
            REMOVE_LABEL_BRIEF,
            move |pool, context, arguments| async move {
                let (reference, label) = (arguments.str("task_id"), arguments.str("label"));
                change(pool, current_machine, context, reference, label, false).await
            },
        ),
    ]
}

/// Python's answer to a label write that wrote nothing. A claim refusal is the
/// `task_error` envelope (`_authorization.py:87-136`); a rule is `{"error": ...}`.
pub(super) fn refusal_answer(action: &str, refusal: &LabelRefusal) -> Value {
    let error = refusal.message(action);
    match refusal {
        LabelRefusal::Claim {
            owner,
            sessionless: true,
            ..
        } => json!({
            "success": false,
            "status": "error",
            "error": error,
            "error_code": "SESSION_REQUIRED",
            "claimed_by": owner.to_string(),
        }),
        LabelRefusal::Claim { owner, .. } => json!({
            "success": false,
            "status": "error",
            "error": error,
            "error_code": "TASK_CLAIM_CONFLICT",
            "claimed_by": owner.to_string(),
            "message": SANCTIONED_PATH,
        }),
        LabelRefusal::Rule(_) | LabelRefusal::Storage(_) | LabelRefusal::Unresolved(_) => {
            json!({"error": error})
        }
    }
}

async fn change(
    pool: Arc<Pool>,
    current_machine: Uuid,
    context: ToolContext,
    reference: Option<&str>,
    label: Option<&str>,
    add: bool,
) -> Result<Value, ToolError> {
    let action = if add { "add_label" } else { "remove_label" };
    let reference = reference.ok_or_else(|| raised("task_id is required"))?;
    let label = label.ok_or_else(|| raised("label is required"))?;
    let session = caller(&context, action)?;
    let (task_id, row) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let id = match scope::task_id(&client, &context, reference, None).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": error})),
        };
        let task_id = Uuid::parse_str(&id).map_err(raised)?;
        let row = client
            .query_opt(
                "SELECT seq_num, project_id FROM tasks WHERE id = $1",
                &[&task_id],
            )
            .await
            .map_err(raised)?;
        (task_id, row)
    };
    let missing = || Ok(json!({"error": format!("Task {reference} not found")}));
    let Some(row) = row else {
        return missing();
    };
    let seq: Option<i32> = row.try_get(0).map_err(raised)?;
    let task_ref = seq.map_or_else(|| task_id.to_string(), |seq| format!("#{seq}"));
    // The claim grant is judged in the caller's own project, as Python's
    // `is_operator_coordinator` judges it; the task's stands in only for a call without one.
    let project_id = match caller_project(&context)? {
        Some(project) => project,
        None => row.try_get(1).map_err(raised)?,
    };
    let write = ClaimedWrite {
        project_id,
        task_id,
        caller: session,
        current_machine,
    };
    match labels::change_label(&pool, &write, label, add).await {
        Ok(Ok(())) => Ok(json!({"success": true, "task_id": task_id.to_string()})),
        // Python's tool lets storage's `ValueError` propagate (`_lifecycle_labels.py:84-88`).
        Ok(Err(LabelRefusal::Storage(message) | LabelRefusal::Unresolved(message))) => {
            Err(raised(message))
        }
        Ok(Err(refusal)) => Ok(refusal_answer(action, &refusal)),
        Err(ClaimedWriteError::Refused(refusal)) => Ok(refusal_answer(
            action,
            &LabelRefusal::claim(refusal, task_ref),
        )),
        Err(ClaimedWriteError::Write(WriteError::NotFound(_))) => missing(),
        Err(ClaimedWriteError::Write(
            error @ (WriteError::Invalid(_) | WriteError::PolicyUnavailable(_)),
        )) => Ok(json!({"error": error.to_string()})),
        Err(ClaimedWriteError::Write(error)) => Err(write_failure(error)),
    }
}
