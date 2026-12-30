//! Closes the call of an after-tool hook that is archived without running. The hook ends its own
//! call and nothing else: no rule runs, no file is credited, and the hook is never marked as run.

use std::sync::Arc;
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::engine::observers::task_bindings::complete_archived;
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::Map;
use uuid::Uuid;

use super::UnboundCheckoutBackend;
use super::lanes::{LaneHandles, LaneShellLedger};
use crate::front_door::hook_runtime::git_operation_ownership::{
    GitOperationScope, settle_hub_archived_call,
};
use crate::hook_edit_owners::{HookEditOwner, HookEditScope};
use crate::hook_handlers::shell_receipts::ShellReceiptOwner;

const BINDINGS: &str = "task_tool_bindings";

/// Logs an archived after-tool hook that proves no ended call, so it closes nothing.
pub(super) fn log_unproven(reason: &'static str) {
    tracing::warn!(
        target: "gobby.hooks",
        event_type = "after_tool",
        reason,
        "archived hook closes no call"
    );
}

/// Logs an archived after-tool hook whose shell command never parses. Its call stays open.
pub(super) fn log_unparsable(session: Option<Uuid>) {
    tracing::warn!(
        target: "gobby.hooks",
        event_type = "after_tool",
        reason = "envelope",
        class = "parse",
        session_id = session.map(tracing::field::display),
        "archived hook closes no call"
    );
}

/// Ends what the call holds, each part in its own write and one connection at a time. The task
/// binding goes last: until then a failed close finds the call again on its next try.
pub(super) async fn close(
    handles: &LaneHandles,
    (session, scope): (Uuid, HookMutationScope),
    epoch: EpochScope,
    event: &HookEvent,
    deadline: Instant,
) -> anyhow::Result<()> {
    let operation_scope = GitOperationScope {
        session_id: session,
        machine_id: scope.machine_id,
    };
    if let EpochScope::Remote(machine) = epoch {
        anyhow::ensure!(machine == scope.machine_id, "archive admission mismatch");
        if event.event_type == HookEventType::AfterTool {
            // A node's archived result can end its stored call without touching local
            // shell receipts, worktree attribution or verification credit.
            settle_hub_archived_call(
                &handles.pool,
                operation_scope,
                scope.project_id,
                deadline,
                event,
                None,
            )
            .await?;
        }
        return Ok(());
    }
    let receipts = ShellReceiptOwner::new(
        Arc::clone(&handles.pool),
        LaneShellLedger,
        scope,
        handles.hub,
    )
    .with_cutoff(Some(deadline));
    let Some(variables) = receipts.scoped_variables(session).await? else {
        return Ok(());
    };
    let mut own = event.clone();
    own.data.remove("verification_execution_id");
    receipts
        .end_archived_credit(session, &variables, &own)
        .await?;
    let Some(calls) = variables.get(BINDINGS) else {
        return Ok(());
    };
    let mut trial = Map::from_iter([(BINDINGS.to_owned(), calls.clone())]);
    let call_id = match complete_archived(&mut trial, event) {
        Ok(Some(call_id)) => call_id,
        Ok(None) => return Ok(()),
        Err(_) => {
            log_unproven("stored_call");
            return Ok(());
        }
    };
    receipts
        .settle_archived(session, &variables, &call_id)
        .await?;
    // A final result can arrive under another id, so the edits are released by the call's own.
    own.lifecycle.request_id = Some(call_id.clone());
    HookEditOwner::new(Arc::clone(&handles.pool), || UnboundCheckoutBackend, None)
        .release_worktree_edit_calls(
            HookEditScope {
                session,
                project: scope.project_id,
                machine: scope.machine_id,
                epoch: EpochScope::Local,
                deadline,
            },
            &own,
        )
        .await?;
    settle_hub_archived_call(
        &handles.pool,
        operation_scope,
        scope.project_id,
        deadline,
        event,
        Some(&call_id),
    )
    .await?;
    Ok(())
}
