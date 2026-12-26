use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::files_home::DirectoryScan;
use gobby_core::postgres_pool::{Pool, TransactionError, statement_refusal};
use tokio::sync::watch;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::admission::lock_admission;
use crate::executor::{ActionResult, ShellResult};
use crate::jobs::{lock_job, storage_error};
use crate::model::RunStatus;
use crate::output_files::{OutputFiles, remove_outputs};
use crate::write::write;

use super::RunOutcome;

/// The runs one cleanup write deletes at most, so that it fits its time limit however long the
/// history is.
const CLEANUP_PAGE: i64 = 500;

/// Deletes expired runs page by page. No page is started once `stop` is set.
pub(super) async fn cleanup(
    db: &Pool,
    files: Option<&OutputFiles>,
    days: i64,
    now: DateTime<Utc>,
    stop: &watch::Sender<bool>,
) -> Result<(), DomainError> {
    let cutoff = TimeDelta::try_days(days)
        .filter(|age| *age > TimeDelta::zero())
        .and_then(|age| now.checked_sub_signed(age))
        .ok_or_else(|| DomainError::new(DomainErrorClass::Validation, "invalid cron retention"))?;
    while !*stop.borrow() {
        let deleted = write(db, async |tx| {
            let ids = tx
                .query(
                    "SELECT id FROM cron_runs
                      WHERE created_at < $1 AND status NOT IN ('pending', 'running')
                      ORDER BY created_at, id LIMIT $2 FOR UPDATE",
                    &[&cutoff, &CLEANUP_PAGE],
                )
                .await
                .map_err(storage_error)?
                .into_iter()
                .map(|row| row.try_get(0).map_err(storage_error))
                .collect::<Result<Vec<Uuid>, _>>()?;
            if !ids.is_empty() {
                tx.execute("DELETE FROM cron_runs WHERE id = ANY($1::uuid[])", &[&ids])
                    .await
                    .map_err(storage_error)?;
            }
            Ok(ids)
        })
        .await?;
        if deleted.is_empty() {
            break;
        }
        if let Some(files) = files {
            remove_outputs(files, deleted).await;
        }
    }
    Ok(())
}

pub(super) async fn retry_orphans(
    db: &Pool,
    files: &OutputFiles,
    cursor: &mut Option<DirectoryScan>,
) -> Result<(), DomainError> {
    let reader = files.clone();
    let mut current = cursor.take();
    let (continuation, page) = tokio::task::spawn_blocking(move || {
        let page = reader.orphan_candidates(&mut current);
        (current, page)
    })
    .await
    .map_err(DomainError::internal)?;
    *cursor = continuation;
    let ids = match page {
        Ok(ids) => ids,
        Err(error) => {
            tracing::warn!(%error, "could not scan orphaned cron output");
            return Ok(());
        }
    };
    if ids.is_empty() {
        return Ok(());
    }
    // A run's row commits before its output is captured, so listing first means a listed file
    // without a row has lost it. Run IDs are never reused: the file stays an orphan even if the
    // lease is lost after this commit.
    let existing = write(db, async |tx| {
        tx.query(
            "SELECT id FROM cron_runs WHERE id = ANY($1::uuid[])",
            &[&ids],
        )
        .await
        .map_err(storage_error)?
        .into_iter()
        .map(|row| row.try_get(0).map_err(storage_error))
        .collect::<Result<std::collections::HashSet<Uuid>, _>>()
    })
    .await?;
    let orphaned = ids
        .into_iter()
        .filter(|id| !existing.contains(id))
        .collect();
    remove_outputs(files, orphaned).await;
    Ok(())
}

pub(super) async fn sweep(
    db: &Pool,
    machine_id: Uuid,
    owner_id: Uuid,
    timeout_seconds: i64,
    live: &[Uuid],
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let cutoff = TimeDelta::try_seconds(timeout_seconds)
        .filter(|timeout| *timeout > TimeDelta::zero())
        .and_then(|timeout| now.checked_sub_signed(timeout))
        .ok_or_else(|| {
            DomainError::new(DomainErrorClass::Validation, "invalid cron running timeout")
        })?;
    write(db, async |tx| {
        lock_admission(tx).await?;
        let owned_children = tx
            .query(
                "SELECT r.id FROM cron_runs r JOIN cron_jobs j ON j.id = r.cron_job_id
              WHERE r.machine_id = $1 AND r.scheduler_owner = $2
                AND r.status IN ('pending', 'running') AND NOT (r.id = ANY($3::uuid[]))
                AND j.action_type IN ('agent_spawn', 'pipeline')
              ORDER BY j.id, r.id FOR UPDATE OF j, r",
                &[&machine_id, &owner_id.to_string(), &live],
            )
            .await
            .map_err(storage_error)?
            .iter()
            .map(|row| row.try_get::<_, Uuid>(0).map_err(storage_error))
            .collect::<Result<Vec<_>, _>>()?;
        if !owned_children.is_empty() {
            super::recovery::reconcile_children(tx, machine_id, now, Some(&owned_children)).await?;
        }
        tx.execute(
            "UPDATE cron_runs SET status = 'failed', completed_at = $2, error = $3
         WHERE machine_id = $1 AND status = 'running' AND NOT (id = ANY($5::uuid[]))
           AND COALESCE(started_at, triggered_at, created_at) < $4",
            &[
                &machine_id,
                &now,
                &format!("Cron run exceeded running timeout ({timeout_seconds}s)"),
                &cutoff,
                &live,
            ],
        )
        .await
        .map_err(storage_error)?;
        tx.execute(
            "UPDATE cron_runs SET status = 'failed', completed_at = $3, error = $4
         WHERE machine_id = $1 AND scheduler_owner = $2 AND status IN ('pending', 'running')
           AND NOT (id = ANY($5::uuid[]))",
            &[
                &machine_id,
                &owner_id.to_string(),
                &now,
                &"Orphaned cron run had no live scheduler task at dispatch time",
                &live,
            ],
        )
        .await
        .map_err(storage_error)?;
        Ok(())
    })
    .await
}

/// The cron sessions of machine `$1` whose run has finished, with everything it started.
const FINISHED_PARENTS: &str = "SELECT s.id
     FROM sessions s JOIN cron_runs r ON s.machine_id = r.machine_id
     JOIN cron_jobs j ON j.id = r.cron_job_id AND s.project_id = j.project_id
     LEFT JOIN pipeline_executions p ON p.id = r.pipeline_execution_id
     LEFT JOIN agent_runs a ON a.id = r.agent_run_id
     WHERE r.machine_id = $1
       AND s.source = 'cron' AND s.status NOT IN ('deleted', 'expired')
       AND starts_with(s.external_id, 'cron-' || j.id::text || '-' || r.id::text || '-')
       AND r.status IN ('dispatched', 'completed', 'failed', 'skipped')
       AND NOT (r.status = 'failed' AND r.agent_run_id IS NULL
                AND starts_with(COALESCE(r.error, ''), 'cron_spawn_identity_held:')
                AND EXISTS (SELECT 1 FROM agent_runs held WHERE held.parent_session_id = s.id
                             AND held.status IN ('queued', 'pending', 'running')))
       AND CASE WHEN r.pipeline_execution_id IS NOT NULL THEN p.status IN ('completed', 'failed', 'cancelled')
                WHEN r.agent_run_id IS NOT NULL THEN a.status IN ('success', 'error', 'timeout', 'cancelled')
                ELSE r.status IN ('completed', 'failed', 'skipped') END";

/// The finished parents by id. The connection is back in the pool before any of them is closed.
async fn finished_parents(db: &Pool, machine_id: Uuid) -> Result<Vec<Row>, DomainError> {
    let client = db.get().await.map_err(DomainError::internal)?;
    client
        .query(&format!("{FINISHED_PARENTS} ORDER BY s.id"), &[&machine_id])
        .await
        .map_err(storage_error)
}

/// Closes each finished parent in its own commit, so one that cannot close holds back no
/// other. None is started once `stop` is set.
pub(super) async fn reap_finished_parents(
    db: &Pool,
    machine_id: Uuid,
    now: DateTime<Utc>,
    stop: &watch::Sender<bool>,
) -> Result<(), DomainError> {
    let parents = finished_parents(db, machine_id).await?;
    // The whole condition again, because a parent may have changed since it was selected.
    let close = format!(
        "UPDATE sessions SET status = 'deleted', updated_at = $2
         WHERE id = $3 AND status NOT IN ('deleted', 'expired')
           AND id IN ({FINISHED_PARENTS} AND s.id = $3)"
    );
    for row in parents {
        if *stop.borrow() {
            break;
        }
        let session_id: Uuid = row.try_get(0).map_err(storage_error)?;
        let mut refused = false;
        let result = write(db, async |tx| {
            if *stop.borrow() {
                return Ok(());
            }
            if let Err(error) = tx.execute(&close, &[&machine_id, &now, &session_id]).await {
                if let TransactionError::Server(source) = &error
                    && let Some(sqlstate) = statement_refusal(source) {
                    tracing::warn!(%session_id, sqlstate, "a finished cron session could not be closed");
                    refused = true;
                }
                return Err(storage_error(error));
            }
            Ok(())
        }).await;
        if !refused {
            result?;
        }
    }
    Ok(())
}

pub(super) async fn finish(
    db: &Pool,
    machine_id: Uuid,
    owner_id: Uuid,
    run_id: Uuid,
    outcome: RunOutcome,
    now: DateTime<Utc>,
) -> Result<bool, DomainError> {
    let (status, output, error, capture) = match outcome {
        RunOutcome::Completed => (RunStatus::Completed, None, None, None),
        RunOutcome::Failed(error) => (RunStatus::Failed, None, Some(error), None),
        RunOutcome::Skipped => (RunStatus::Skipped, None, None, None),
        RunOutcome::Action(ActionResult {
            status,
            output,
            error,
        }) => (status, output, error, None),
        RunOutcome::Shell(ShellResult { action, capture }) => {
            if capture.run_id != run_id
                || (capture.input_error.is_some() && action.status != RunStatus::Failed)
            {
                return Err(DomainError::new(
                    DomainErrorClass::Validation,
                    "cron completion does not match its capture",
                ));
            }
            (action.status, action.output, action.error, Some(capture))
        }
    };
    let status = match status {
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Skipped => "skipped",
        RunStatus::Dispatched if capture.is_none() => "dispatched",
        _ => {
            return Err(DomainError::new(
                DomainErrorClass::Validation,
                "invalid cron action outcome status",
            ));
        }
    };
    let output = output.map(postgres_text);
    let error = error.map(postgres_text);
    let owner = owner_id.to_string();
    write(db, async |tx| {
    lock_admission(tx).await?;
    let Some(row) = tx
        .query_opt(
            "SELECT cron_job_id FROM cron_runs
             WHERE id = $1 AND machine_id = $2 AND scheduler_owner = $3
               AND status IN ('pending', 'running')",
            &[&run_id, &machine_id, &owner],
        )
        .await
        .map_err(storage_error)?
    else {
        return Ok(false);
    };
    let job_id: Uuid = row.try_get(0).map_err(storage_error)?;
    let Some(job) = lock_job(tx, None, job_id).await? else {
        return Ok(false);
    };
    let changed = if let Some(capture) = capture {
        let bytes_seen = i64::try_from(capture.bytes_seen).map_err(DomainError::internal)?;
        let raw_ref = capture.input_error.is_none().then_some(capture.reference.as_str());
        tx.execute(
            "UPDATE cron_runs SET status = $4, completed_at = $5, error = $6, output = $7,
                 output_bytes_seen = $8, output_truncated = $9, output_raw_ref = $10
             WHERE id = $1 AND machine_id = $2 AND scheduler_owner = $3
               AND status IN ('pending', 'running')",
            &[
                &run_id,
                &machine_id,
                &owner,
                &status,
                &now,
                &error,
                &output,
                &bytes_seen,
                &capture.truncated,
                &raw_ref,
            ],
        )
        .await
    } else {
        tx.execute(
            "UPDATE cron_runs r SET status = $4, completed_at = $5, error = $6,
                 output = COALESCE($7, r.output)
             FROM cron_jobs j
             WHERE r.id = $1 AND r.machine_id = $2 AND r.scheduler_owner = $3
               AND r.status IN ('pending', 'running') AND j.id = r.cron_job_id
               AND ($4 <> 'dispatched' OR (
                    j.action_type = 'pipeline' AND r.agent_run_id IS NULL AND EXISTS (
                        SELECT 1 FROM pipeline_executions p
                        WHERE p.id = r.pipeline_execution_id AND p.project_id = j.project_id
                    )
               ) OR (
                    j.action_type = 'agent_spawn' AND r.pipeline_execution_id IS NULL AND EXISTS (
                        SELECT 1 FROM agent_runs a JOIN sessions s ON s.id = a.parent_session_id
                        WHERE a.id = r.agent_run_id AND s.project_id = j.project_id
                          AND s.machine_id = r.machine_id AND s.source = 'cron'
                          AND s.external_id = 'cron-' || j.id::text || '-' || r.id::text || '-agent-spawn'
                    )
               ))",
            &[&run_id, &machine_id, &owner, &status, &now, &error, &output],
        )
        .await
    }
    .map_err(storage_error)?;
    if changed == 0 {
        return Ok(false);
    }
    let failures = if status == "failed" {
        i32::try_from(job.consecutive_failures + 1).unwrap_or(i32::MAX)
    } else {
        0
    };
    tx.execute(
        "UPDATE cron_jobs SET last_run_at = $2, last_status = $3, updated_at = $2,
             consecutive_failures = $4
         WHERE id = $1",
        &[&job_id, &now, &status, &failures],
    )
    .await
    .map_err(storage_error)?;
    Ok(true)
    }).await
}

/// Whether the run holds `outcome` as a [`finish`] with `now` stored it. `completed_at` tells
/// that write from any other; only a dispatched run moves on, once its child ends.
pub(super) async fn holds_outcome(
    db: &Pool,
    machine_id: Uuid,
    owner_id: Uuid,
    run_id: Uuid,
    outcome: &RunOutcome,
    now: DateTime<Utc>,
) -> Result<bool, DomainError> {
    let dispatched = matches!(
        outcome,
        RunOutcome::Action(ActionResult {
            status: RunStatus::Dispatched,
            ..
        })
    );
    let client = db.get().await.map_err(DomainError::internal)?;
    client
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM cron_runs
                  WHERE id = $1 AND machine_id = $2 AND scheduler_owner = $3
                    AND status NOT IN ('pending', 'running')
                    AND (completed_at = $4
                         OR ($5 AND status IN ('completed', 'failed', 'skipped')))
             )",
            &[
                &run_id,
                &machine_id,
                &owner_id.to_string(),
                &now,
                &dispatched,
            ],
        )
        .await
        .map_err(storage_error)?
        .try_get(0)
        .map_err(storage_error)
}

fn postgres_text(text: String) -> String {
    if text.contains('\0') {
        text.replace('\0', "\u{fffd}")
    } else {
        text
    }
}
