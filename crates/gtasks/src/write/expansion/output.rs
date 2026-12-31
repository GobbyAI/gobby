//! Which tasks an expansion run produced, and deleting them (`tasks/expansion/_reset.py`).

use std::collections::BTreeSet;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_plans::expansion_runs::{self, ExpansionRun};
use serde_json::json;
use uuid::Uuid;

use super::{ExpansionApply, FILE_SOURCE, project_of, reference, set_artifact, uuids};
use crate::write::annotations::set_source_files_in;
use crate::write::create::{TaskSeqAllocation, lock_existing};
use crate::write::crud::{DeleteMode, delete_in, lock_delete_holders};
use crate::write::{WriteError, column};

/// Output is looked for in this many runs of a task.
const RUNS_SEARCHED: i64 = 50;

/// What a reset removed (`ResetExpansionOutputResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetOutput {
    pub parent_task_id: Uuid,
    pub run_id: Option<Uuid>,
    pub deleted_task_ids: Vec<Uuid>,
}

/// The tasks of `run` that still exist, with the phase epics between them and `parent`.
///
/// Only a chain that reaches `parent` adds its epics: a phase under a declared root has ancestors
/// that the run did not create.
async fn targets(
    tx: &Transaction<'_>,
    parent: Uuid,
    run: &ExpansionRun,
) -> Result<BTreeSet<Uuid>, WriteError> {
    let created = uuids(run.created_task_ids.as_ref());
    if created.is_empty() {
        return Ok(BTreeSet::new());
    }
    tx.query(
        "WITH RECURSIVE up(origin, id, parent_task_id, path) AS (
             SELECT id, id, parent_task_id, ARRAY[id] FROM tasks WHERE id = ANY($1)
             UNION ALL
             SELECT up.origin, t.id, t.parent_task_id, up.path || t.id
             FROM up JOIN tasks t ON t.id = up.parent_task_id
             WHERE up.id <> $2 AND NOT t.id = ANY(up.path)
         )
         SELECT origin FROM up
         UNION
         SELECT unnest(path) FROM up WHERE id = $2",
        &[&created, &parent],
    )
    .await?
    .iter()
    .map(|row| column(row, 0))
    .filter(|id| !matches!(id, Ok(id) if *id == parent))
    .collect()
}

/// The latest run of `parent` whose remaining output blocks another apply. Output closed as moot,
/// with only moot children, does not.
pub(super) async fn blocking_output(
    tx: &Transaction<'_>,
    parent: Uuid,
) -> Result<Option<ExpansionRun>, WriteError> {
    for run in expansion_runs::list_for_task(tx, parent, RUNS_SEARCHED).await? {
        let targets: Vec<Uuid> = targets(tx, parent, &run).await?.into_iter().collect();
        let blocks = tx
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM tasks
                     WHERE (id = ANY($1) OR parent_task_id = ANY($1))
                       AND (closed_at IS NULL OR closed_reason IS DISTINCT FROM 'moot'))",
                &[&targets],
            )
            .await?;
        if column(&blocks, 0)? {
            return Ok(Some(run));
        }
    }
    Ok(None)
}

async fn reset_run(
    tx: &Transaction<'_>,
    parent: Uuid,
    run_id: Option<Uuid>,
) -> Result<Option<ExpansionRun>, WriteError> {
    let Some(run_id) = run_id else {
        for run in expansion_runs::list_for_task(tx, parent, RUNS_SEARCHED).await? {
            if !targets(tx, parent, &run).await?.is_empty() {
                return Ok(Some(run));
            }
        }
        return Ok(None);
    };
    let run = expansion_runs::get(tx, run_id)
        .await?
        .ok_or_else(|| WriteError::Invalid(format!("Expansion run {run_id} not found")))?;
    if run.parent_task_id != parent {
        return Err(WriteError::Invalid(format!(
            "Expansion run {run_id} does not belong to task {parent}"
        )));
    }
    Ok(Some(run))
}

/// Every reason to keep the targets, read under their row locks (`_reset.py:180-209`).
async fn refuse_started(tx: &Transaction<'_>, targets: &[Uuid]) -> Result<(), WriteError> {
    const REASONS: [&str; 5] = [
        "is claimed",
        "has linked commits",
        "is closed",
        "is escalated",
        "has isolation artifacts",
    ];
    let mut problems = Vec::new();
    let rows = tx
        .query(
            "SELECT t.id, t.seq_num,
                    t.claimed_by_session_id IS NOT NULL,
                    COALESCE(t.commits::jsonb, '[]'::jsonb) <> '[]'::jsonb
                        OR t.closed_commit_sha IS NOT NULL,
                    t.closed_at IS NOT NULL,
                    t.is_escalated IS TRUE OR t.escalated_at IS NOT NULL,
                    COALESCE(a.worktree_path, a.worktree_id::text, a.clone_path,
                             a.clone_id::text) IS NOT NULL
             FROM tasks t LEFT JOIN task_artifacts a ON a.task_id = t.id
             WHERE t.id = ANY($1) ORDER BY t.id",
            &[&targets],
        )
        .await?;
    for row in &rows {
        let id: Uuid = column(row, 0)?;
        let name = reference(id, column(row, 1)?);
        for (offset, reason) in REASONS.into_iter().enumerate() {
            if column(row, offset + 2)? {
                problems.push(format!("{name} {reason}"));
            }
        }
        let children = tx
            .query(
                "SELECT id, seq_num FROM tasks
                 WHERE parent_task_id = $1 AND NOT id = ANY($2) ORDER BY seq_num, id",
                &[&id, &targets],
            )
            .await?;
        for child in &children {
            let child = reference(column(child, 0)?, column(child, 1)?);
            problems.push(format!("{name} has non-expansion child {child}"));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(WriteError::Invalid(format!(
        "Cannot reset expansion output: {}",
        problems.join("; ")
    )))
}

/// Declares the files of a run's tasks again, as `expansion` files, in one transaction.
pub(crate) async fn wire_files(
    pool: &Pool,
    wired: &[(Uuid, Vec<String>)],
) -> Result<(), WriteError> {
    pool.fenced_transaction(None, async |tx| {
        for (task, files) in wired {
            set_source_files_in(tx, &task.to_string(), files, FILE_SOURCE).await?;
        }
        Ok(())
    })
    .await
}

/// Deletes the tasks one expansion run generated, or none of them. Also returns the remaining
/// parents that a deletion may have left without children, for the caller's close walk.
pub(crate) async fn reset_in(
    pool: &Pool,
    parent: Uuid,
    run_id: Option<Uuid>,
) -> Result<(ResetOutput, Vec<String>), WriteError> {
    let project = pool
        .transaction(None, async |tx| project_of(tx, parent).await)
        .await?
        .to_string();
    pool.fenced_transaction(Some(&TaskSeqAllocation(&project)), async |tx| {
        reset_tx(tx, &project, parent, run_id).await
    })
    .await
}

/// [`reset_in`] inside the caller's transaction, which must hold no task row yet: the reset takes
/// its advisory locks and then locks leaves before their ancestors.
pub(crate) async fn reset_tx(
    tx: &Transaction<'_>,
    project: &str,
    parent: Uuid,
    run_id: Option<Uuid>,
) -> Result<(ResetOutput, Vec<String>), WriteError> {
    tx.acquire_lock(&TaskSeqAllocation(project)).await?;
    tx.acquire_lock(&ExpansionApply(parent)).await?;
    let mut result = ResetOutput {
        parent_task_id: parent,
        run_id,
        deleted_task_ids: Vec::new(),
    };
    let Some(run) = reset_run(tx, parent, run_id).await? else {
        set_artifact(tx, parent, "expansion_run_id", json!(null)).await?;
        return Ok((result, Vec::new()));
    };
    result.run_id = Some(run.id);
    let targets: Vec<Uuid> = targets(tx, parent, &run).await?.into_iter().collect();
    // Leaves before their ancestors, as a close locks them. The row locks also hold off new
    // children and artifacts through their foreign keys.
    let ids: Vec<String> = targets.iter().map(Uuid::to_string).collect();
    let ordered = lock_existing(tx, &ids).await?;
    for id in &ordered {
        tx.query_opt(
            "SELECT 1 FROM task_artifacts WHERE task_id = $1 FOR UPDATE",
            &[id],
        )
        .await?;
    }
    refuse_started(tx, &targets).await?;
    let checked = lock_delete_holders(tx, ids.into_iter().collect()).await?;

    let mode = DeleteMode {
        cascade: false,
        unlink: true,
    };
    let mut vacated = BTreeSet::new();
    for id in ordered {
        let deleted = delete_in(tx, &id.to_string(), mode, &checked).await?;
        if deleted.found {
            result.deleted_task_ids.push(id);
        }
        vacated.extend(deleted.closure_intent);
    }
    for id in &result.deleted_task_ids {
        vacated.remove(&id.to_string());
    }
    let current: Option<Uuid> = match tx
        .query_opt(
            "SELECT expansion_run_id::text::uuid FROM task_artifacts WHERE task_id = $1",
            &[&parent],
        )
        .await?
    {
        Some(row) => column(&row, 0)?,
        None => None,
    };
    if current.is_none_or(|current| current == run.id) {
        set_artifact(tx, parent, "expansion_run_id", json!(null)).await?;
    }
    expansion_runs::append_log(
        tx,
        run.id,
        "info",
        "Reset expansion output",
        json!({"deleted_task_ids": result.deleted_task_ids}),
    )
    .await?;
    Ok((result, vacated.into_iter().collect()))
}
