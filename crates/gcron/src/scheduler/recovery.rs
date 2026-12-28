use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use crate::admission::lock_admission;
use crate::jobs::storage_error;
use crate::output_files::{InterruptedCapture, OutputFiles};
use crate::write::write;

use super::{HeldRun, RecoveryReport, StagedCapture};

const INTERRUPTED: &str = "Cron run was interrupted by a daemon restart";
const RETRY_DELAY: TimeDelta = TimeDelta::seconds(60);

pub(super) async fn reconcile(
    db: &Pool,
    machine_id: Uuid,
    files: Option<&OutputFiles>,
    now: DateTime<Utc>,
) -> Result<RecoveryReport, DomainError> {
    let retry_at = now.checked_add_signed(RETRY_DELAY).ok_or_else(|| {
        DomainError::new(DomainErrorClass::Validation, "invalid cron recovery time")
    })?;
    write(db, async |tx| {
        lock_admission(tx).await?;
        // Take job locks before touching their runs, as scheduled admission and job deletion do.
        tx.query(
            "SELECT j.id FROM cron_jobs j WHERE EXISTS (
             SELECT 1 FROM cron_runs r WHERE r.cron_job_id = j.id
               AND r.machine_id = $1 AND r.status IN ('pending', 'running')
         ) ORDER BY j.id FOR UPDATE OF j",
            &[&machine_id],
        )
        .await
        .map_err(storage_error)?;
        let (dispatched, held) = reconcile_children(tx, machine_id, now, None).await?;
        let interrupted = tx
            .query(
                "UPDATE cron_runs r
         SET status = 'interrupted', completed_at = COALESCE(r.completed_at, $2),
             error = COALESCE(r.error, $3)
         FROM cron_jobs j
         WHERE r.cron_job_id = j.id AND r.machine_id = $1 AND r.status IN ('pending', 'running')
         RETURNING r.cron_job_id, r.id, (r.started_at IS NOT NULL AND j.action_type = 'shell')",
                &[&machine_id, &now, &INTERRUPTED],
            )
            .await
            .map_err(storage_error)?;
        let mut jobs = Vec::with_capacity(interrupted.len());
        let mut shell_runs = Vec::new();
        for row in &interrupted {
            jobs.push(row.try_get::<_, Uuid>(0).map_err(storage_error)?);
            if files.is_some() && row.try_get::<_, bool>(2).map_err(storage_error)? {
                shell_runs.push(row.try_get::<_, Uuid>(1).map_err(storage_error)?);
            }
        }
        let staged_captures = match files {
            Some(files) if !shell_runs.is_empty() => {
                inspect_captures(tx, files, shell_runs).await?
            }
            _ => Vec::new(),
        };
        let requeued = tx
            .execute(
                "UPDATE cron_jobs SET next_run_at = $2
         WHERE id = ANY($1::uuid[]) AND enabled AND next_run_at > $2",
                &[&jobs, &retry_at],
            )
            .await
            .map_err(storage_error)?;
        Ok(RecoveryReport {
            interrupted: interrupted.len() as u64,
            requeued,
            dispatched,
            held,
            staged_captures,
        })
    })
    .await
}

async fn inspect_captures(
    tx: &Transaction<'_>,
    files: &OutputFiles,
    shell_runs: Vec<Uuid>,
) -> Result<Vec<StagedCapture>, DomainError> {
    let files = files.clone();
    let (staged, unproven) = tokio::task::spawn_blocking(move || {
        let mut staged = Vec::new();
        let mut unproven = Vec::new();
        for run_id in shell_runs {
            match files.interrupted_capture(run_id) {
                Ok(InterruptedCapture::Published) => {}
                Ok(InterruptedCapture::Staged(identity)) => {
                    tracing::warn!(%run_id, ?identity, "interrupted cron output remains staged");
                    staged.push(StagedCapture { run_id, identity });
                }
                Ok(InterruptedCapture::Unproven) => unproven.push(run_id),
                Err(error) => {
                    tracing::warn!(%run_id, %error, "could not verify interrupted cron output");
                    unproven.push(run_id);
                }
            }
        }
        (staged, unproven)
    })
    .await
    .map_err(DomainError::internal)?;
    if !unproven.is_empty() {
        tx.execute(
            "UPDATE cron_runs SET error = error || '. Cron shell output capture is unproven'
             WHERE id = ANY($1::uuid[])",
            &[&unproven],
        )
        .await
        .map_err(storage_error)?;
    }
    Ok(staged)
}

pub(super) async fn reconcile_children(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    now: DateTime<Utc>,
    run_ids: Option<&[Uuid]>,
) -> Result<(u64, Vec<HeldRun>), DomainError> {
    let held = reconcile_spawn_identities(tx, machine_id, now, run_ids).await?;
    let dispatched = tx
        .execute(
            "UPDATE cron_runs r
         SET status = 'dispatched', completed_at = COALESCE(r.completed_at, $2), error = NULL
         FROM cron_jobs j
         WHERE j.id = r.cron_job_id AND r.machine_id = $1 AND r.status IN ('pending', 'running')
           AND ($3::uuid[] IS NULL OR r.id = ANY($3))
           AND ((j.action_type = 'pipeline' AND r.agent_run_id IS NULL AND EXISTS (
                     SELECT 1 FROM pipeline_executions p WHERE p.id = r.pipeline_execution_id
                       AND p.project_id = j.project_id
                       AND p.status IN ('pending', 'running', 'waiting_approval', 'interrupted')
                 )) OR (j.action_type = 'agent_spawn' AND r.pipeline_execution_id IS NULL AND EXISTS (
                     SELECT 1 FROM agent_runs a JOIN sessions s ON s.id = a.parent_session_id
                     WHERE a.id = r.agent_run_id AND s.project_id = j.project_id
                       AND s.machine_id = r.machine_id AND s.source = 'cron'
                       AND s.external_id = 'cron-' || j.id::text || '-' || r.id::text || '-agent-spawn'
                       AND a.status IN ('queued', 'pending', 'running')
                 )))",
            &[&machine_id, &now, &run_ids],
        )
        .await
        .map_err(storage_error)?;
    Ok((dispatched, held))
}

async fn reconcile_spawn_identities(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    now: DateTime<Utc>,
    run_ids: Option<&[Uuid]>,
) -> Result<Vec<HeldRun>, DomainError> {
    let candidates = tx.query(
        "WITH candidates AS (
             SELECT r.id AS run_id, a.id AS agent_id,
                    CASE WHEN a.terminal_id IS NULL THEN 'no_terminal'
                         WHEN t.id IS NULL THEN 'terminal_missing'
                         WHEN a.resume_metadata_json -> 'reconciliation_pending' = 'true'::jsonb
                             THEN 'reconciliation_pending'
                         WHEN t.agent_run_id IS NOT NULL AND t.agent_run_id <> a.id
                             THEN 'terminal_bound_to_another_run'
                         WHEN t.machine_id IS DISTINCT FROM r.machine_id THEN 'terminal_on_another_machine'
                         WHEN t.project_id IS NOT NULL AND t.project_id <> j.project_id
                             THEN 'terminal_in_another_project'
                         WHEN t.state NOT IN ('pending', 'live') THEN 'terminal_' || t.state
                    END AS reason
               FROM cron_runs r
               JOIN cron_jobs j ON j.id = r.cron_job_id
               JOIN sessions s ON s.source = 'cron' AND s.project_id = j.project_id
                AND s.machine_id = r.machine_id
                AND s.external_id = 'cron-' || j.id::text || '-' || r.id::text || '-agent-spawn'
               JOIN agent_runs a ON a.parent_session_id = s.id
                AND a.status IN ('queued', 'pending', 'running')
               LEFT JOIN terminals t ON t.id = a.terminal_id
              WHERE r.machine_id = $1 AND r.status IN ('pending', 'running')
                AND ($2::uuid[] IS NULL OR r.id = ANY($2))
                AND r.agent_run_id IS NULL AND r.pipeline_execution_id IS NULL
                AND j.action_type = 'agent_spawn'
         ) SELECT run_id, array_agg(agent_id ORDER BY agent_id),
                  CASE WHEN count(*) > 1 THEN 'ambiguous' ELSE min(reason) END
             FROM candidates GROUP BY run_id ORDER BY run_id",
        &[&machine_id, &run_ids],
    ).await.map_err(storage_error)?;

    let mut held = Vec::new();
    for row in candidates {
        let run_id: Uuid = row.try_get(0).map_err(storage_error)?;
        let candidates: Vec<Uuid> = row.try_get(1).map_err(storage_error)?;
        let reason: Option<String> = row.try_get(2).map_err(storage_error)?;
        if let Some(reason) = reason {
            let ids = candidates
                .iter()
                .map(Uuid::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let error = format!("cron_spawn_identity_held:{reason}:{ids}");
            let changed = tx.execute(
                "UPDATE cron_runs SET status = 'failed', completed_at = COALESCE(completed_at, $2),
                     error = $3 WHERE id = $1 AND status IN ('pending', 'running') AND agent_run_id IS NULL",
                &[&run_id, &now, &error],
            ).await.map_err(storage_error)?;
            if changed == 1 {
                held.push(HeldRun {
                    run_id,
                    reason,
                    candidates,
                });
            }
        } else if let [candidate] = candidates.as_slice() {
            tx.execute(
                "UPDATE cron_runs SET agent_run_id = $2
                 WHERE id = $1 AND status IN ('pending', 'running') AND agent_run_id IS NULL",
                &[&run_id, candidate],
            )
            .await
            .map_err(storage_error)?;
        }
    }
    Ok(held)
}
