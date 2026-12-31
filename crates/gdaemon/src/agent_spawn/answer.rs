//! What a spawn on this machine answers, and the error that a failed launch leaves behind.

use gobby_core::postgres_pool::Pool;
use gobby_core::redaction::redact_and_bound;
use gobby_terminals::workspace_placement::PlacementAttempt;
use serde_json::{Value, json};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::hub_launch::HubLaunchReply;
use crate::nodes::agents::launch::LaunchFailure;

use super::preflight::Selection;
use super::request::SpawnArgs;

pub(super) const NOT_STARTED: &str = "Agent launch failed before startup";
/// The longest launch error that a run keeps, in characters.
const ERROR_LIMIT: usize = 1_024;

/// What the launch reports to a spawn that waits for it.
pub(super) enum RemoteAnswer {
    /// The node admitted the attempt.
    Accepted,
    /// The launch on this machine started.
    Started(Box<HubLaunchReply>),
    /// With the reason that the launch or the node gave, if it gave one.
    Refused(Option<String>),
    InDoubt,
    PromptFailed(&'static str),
}

/// The error of a refused launch: the launcher's text without the prompt or secrets.
pub(super) fn refused_launch(error: Option<&str>, prompt: &str) -> String {
    let error = scrubbed(error.unwrap_or_default(), prompt);
    if error.is_empty() {
        NOT_STARTED.to_owned()
    } else {
        error
    }
}

/// The error of a failed preparation. Its detail can name local paths, so only the log gets it.
pub(super) fn failed_preparation(run: Uuid, failure: &LaunchFailure, prompt: &str) -> String {
    let reason = json!(failure.reason);
    let reason = reason.as_str().unwrap_or_default();
    let detail = scrubbed(&failure.detail, prompt);
    tracing::warn!(run_id = %run, stage = "prepare", reason, detail, "Agent launch preparation failed");
    format!("Agent launch preparation failed: {reason}")
}

fn scrubbed(text: &str, prompt: &str) -> String {
    let text = if prompt.is_empty() {
        text.to_owned()
    } else {
        text.replace(prompt, "[redacted prompt]")
    };
    redact_and_bound(text.trim(), ERROR_LIMIT).unwrap_or_default()
}

/// The answer before the launch. Without a placement, Python answers it at once.
pub(super) fn starting(
    selection: &Selection,
    args: &SpawnArgs,
    run: Uuid,
    child: Uuid,
    grant: Option<&Value>,
) -> Value {
    let reasoning = selection.reasoning(args);
    let checkout = &selection.checkout;
    json!({
        "success": true, "status": "starting", "run_id": run,
        "child_session_id": child, "claim": args.claim,
        "external_write_grant": grant,
        "worktree_id": checkout.worktree, "clone_id": checkout.clone,
        "branch_name": checkout.branch, "checkout_mode": checkout.mode_name(),
        "reasoning": {
            "requested_effort": reasoning.requested_effort,
            "effective_effort": reasoning.effective_effort,
            "required": reasoning.reasoning_required,
            "status": reasoning.status.as_str(),
            "message": reasoning.message,
        },
    })
}

/// Python's answer for a placed launch that started (`build_spawn_response`).
pub(super) async fn placed(
    pool: &Pool,
    placement: PlacementAttempt,
    reply: &HubLaunchReply,
    starting: &Value,
) -> Value {
    let row = row(
        pool,
        "SELECT r.provider || ' agent spawned with session ' || r.child_session_id AS message,
                r.worktree_id, r.clone_id, COALESCE(wt.branch_name, c.branch_name) AS branch_name,
                wt.worktree_path, c.clone_path, wt.base_commit_sha,
                m.ref || ':' || w.ref AS workspace,
                m.ref || ':' || w.ref || ':' || t.ref AS tab_ref,
                m.ref || ':' || w.ref || ':' || t.ref || ':' || p.ref AS pane_ref
         FROM agent_runs r
         LEFT JOIN worktrees wt ON wt.id = r.worktree_id
         LEFT JOIN clones c ON c.id = r.clone_id
         LEFT JOIN workspace_panes p ON p.id = $2
         LEFT JOIN workspace_tabs t ON t.id = p.tab_id
         LEFT JOIN workspaces w ON w.id = t.workspace_id
         LEFT JOIN machines m ON m.id = w.machine_id
         WHERE r.id = $1",
        &[&placement.attempt_id, &placement.pane_id],
    )
    .await;
    let text = |name| column::<String>(row.as_ref(), name);
    let id = |name| column::<Uuid>(row.as_ref(), name);
    let scrubbed = |text: &Option<String>| text.as_deref().map(|text| scrubbed(text, ""));
    let mut answer = json!({
        "success": true,
        "run_id": starting["run_id"],
        "agent_run_id": starting["run_id"],
        "child_session_id": starting["child_session_id"],
        "status": reply.status,
        "checkout_mode": starting["checkout_mode"],
        "branch_name": text("branch_name"),
        "worktree_id": id("worktree_id"),
        "worktree_path": text("worktree_path"),
        "clone_id": id("clone_id"),
        "clone_path": text("clone_path"),
        "base_commit_sha": text("base_commit_sha"),
        "pid": reply.pid,
        "terminal_id": reply.terminal_id,
        "backend": reply.backend,
        "error": scrubbed(&reply.error),
        "error_detail": scrubbed(&reply.error_detail),
        "message": reply.message.clone().or_else(|| text("message")),
        "reuse_outcome": "fresh",
        "reasoning": starting["reasoning"],
        "workspace": text("workspace"),
        "tab_ref": text("tab_ref"),
        "pane_ref": text("pane_ref"),
        "claim": starting["claim"],
    });
    if !starting["worktree_id"].is_null() {
        answer["reuse_outcome"] = json!("reused");
        answer["reused_worktree"] = json!(true);
    }
    answer
}

/// Python's answer for a placed launch that did not start (`finalize_executed_spawn`).
pub(super) async fn placed_failure(pool: &Pool, run: Uuid, error: &str, starting: &Value) -> Value {
    // A checkout made for this run stays in the metadata after its cleanup.
    let row = row(
        pool,
        "SELECT resume_metadata_json ->> 'worktree_id' AS worktree_id,
                resume_metadata_json ->> 'branch_name' AS branch_name
         FROM agent_runs WHERE id = $1",
        &[&run],
    )
    .await;
    let named = |name| {
        column::<String>(row.as_ref(), name).map_or_else(|| starting[name].clone(), Value::from)
    };
    json!({
        "success": false,
        "error": error,
        "run_id": run,
        "worktree_id": named("worktree_id"),
        "branch_name": named("branch_name"),
        "reasoning": starting["reasoning"],
    })
}

/// The launch is settled, so a failed read only leaves its fields empty.
async fn row(pool: &Pool, sql: &str, parameters: &[&(dyn ToSql + Sync)]) -> Option<Row> {
    let client = pool.get().await.ok()?;
    client.query_opt(sql, parameters).await.ok()?
}

fn column<'a, T: tokio_postgres::types::FromSql<'a>>(
    row: Option<&'a Row>,
    name: &str,
) -> Option<T> {
    row?.try_get::<_, Option<T>>(name).ok().flatten()
}
