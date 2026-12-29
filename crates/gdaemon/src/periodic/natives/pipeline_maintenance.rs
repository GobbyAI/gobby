//! Dormant native overlays for pipeline approval expiry and the ordered heartbeat pass.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::SessionVariableMutation;
use gobby_core::telemetry::Telemetry;
use gobby_core::write_fence::WriteFence;
use gobby_pipelines::executions::{
    ExecutionFilter, ExecutionStatus, ExecutionStore, PipelineExecution,
};
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_sessions::mutate::{StatusSink, update_status_in};
use gobby_tasks::write::claims::{pipeline_session_is_live, release_stale_pipeline_claim};
use serde_json::json;
use uuid::Uuid;

use crate::periodic::run_lease::RunLease;

pub(super) const APPROVAL_EXPIRY: &str = "approval-timeout-expiry";
pub(super) const PIPELINE_MAINTENANCE: &str = "pipeline-maintenance";
const APPROVAL_BATCH: i64 = 100;
const STALL_SECONDS: i64 = 120;
const CLOSED_PIPELINE_CHILDREN: &str = "
    SELECT pe.id, s.id FROM pipeline_executions pe
    JOIN sessions s ON s.id = pe.session_id AND s.project_id = pe.project_id
    WHERE pe.created_at < $1 AND s.last_activity < $1
      AND s.machine_id = $2 AND s.status = ANY($3)
      AND s.source = 'pipeline' AND s.session_type = 'terminal'
      AND s.external_id = 'pipeline-' || pe.id::text
      AND ($4::uuid IS NULL OR pe.id = $4) AND ($5::uuid IS NULL OR s.id = $5)
      AND (
          pe.status = 'interrupted'
          OR (pe.status = 'failed' AND pe.failure_error = 'definition_snapshot_unusable')
          OR (pe.status = 'cancelled' AND pe.completed_at < $1 AND pe.updated_at < $1
              AND EXISTS (SELECT 1 FROM step_executions step WHERE step.execution_id = pe.id
                            AND step.status = 'failed' AND step.error = 'Approval timed out'
                            AND step.completed_at < $1))
      )";

pub(crate) async fn recover_closed_pipeline_children(
    pool: Arc<Pool>,
    fence: &WriteFence,
    cutoff: DateTime<Utc>,
    machine: Uuid,
    sink: &StatusSink,
) -> Result<()> {
    let maintenance = Maintenance::new(pool, fence).context("Pipeline recovery lost its lease")?;
    maintenance
        .recover_closed_children(cutoff, machine, sink)
        .await?;
    Ok(())
}

pub(super) fn expiry_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Missing pipeline family context"))?;
    bind(context, Job::Expiry(gobby_sessions::status_sink(family)))
}

pub(super) fn heartbeat_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    bind(context, Job::Heartbeat)
}

fn bind(context: &NativeContext<'_>, job: Job) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Missing pipeline maintenance fence"))?;
    let pool = context
        .family
        .and_then(|family| family.serve_pool())
        .ok_or_else(|| io::Error::other("Missing pipeline maintenance serve pool"))?;
    let maintenance = Maintenance::new(pool, fence)
        .ok_or_else(|| io::Error::other("Pipeline maintenance pool does not match the lease"))?;
    Ok(Arc::new(Step {
        maintenance: Arc::new(maintenance),
        job,
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

#[derive(Clone)]
enum Job {
    Expiry(StatusSink),
    Heartbeat,
}

struct Step {
    maintenance: Arc<Maintenance>,
    job: Job,
    clock: fn() -> SystemTime,
}

impl NativeStep for Step {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let at = context
            .map_or_else(self.clock, |attempt| attempt.utc_anchor)
            .into();
        let maintenance = Arc::clone(&self.maintenance);
        let job = self.job.clone();
        Box::pin(maintenance.lease.clone().run(async move {
            let result = match job {
                Job::Expiry(sink) => maintenance.expire(at, Some(&stop), &sink).await,
                Job::Heartbeat => maintenance
                    .heartbeat(at, Some(&stop), Telemetry::global())
                    .await
                    .map(|pass| {
                        tracing::info!(
                            target: "gobby.workflows",
                            stalled_failed = pass.stalled_failed,
                            stale_task_candidates = pass.stale_task_candidates,
                            stale_tasks_recovered = pass.stale_tasks_recovered,
                            running = pass.running,
                            "pipeline maintenance completed"
                        );
                        pass.running
                    }),
            };
            let (count, error) = match result {
                Ok(count) => (Some(count), None),
                Err(error) => (
                    None,
                    Some(format!("pipeline maintenance: {}", error_class(&error))),
                ),
            };
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count,
            }
        }))
    }
}

pub(super) struct Maintenance {
    lease: RunLease,
    store: ExecutionStore,
}

#[derive(Default)]
pub(super) struct HeartbeatPass {
    pub(super) running: u64,
    pub(super) stalled_failed: u64,
    pub(super) stale_task_candidates: usize,
    pub(super) stale_tasks_recovered: u64,
}

impl Maintenance {
    pub(super) fn new(pool: Arc<Pool>, fence: &WriteFence) -> Option<Self> {
        Some(Self {
            lease: RunLease::new(Arc::clone(&pool), fence)?,
            store: ExecutionStore::new(pool, None),
        })
    }

    async fn fenced<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let capture = self.lease.capture()?;
        let result = capture.clone().scope(work).await;
        ensure!(
            !capture.refused(),
            "pipeline maintenance fence refused a write"
        );
        self.lease.capture()?;
        result
    }

    fn check_running(&self, stop: Option<&NativeStop>) -> Result<()> {
        self.lease.capture()?;
        ensure!(
            !stop.is_some_and(|stop| *stop.0.borrow()),
            "pipeline maintenance stopped"
        );
        Ok(())
    }

    pub(super) async fn expire(
        &self,
        at: DateTime<Utc>,
        stop: Option<&NativeStop>,
        sink: &StatusSink,
    ) -> Result<u64> {
        self.fenced(async {
            self.check_running(stop)?;
            let due = self.store.get_expired_approval_steps_at(APPROVAL_BATCH, at).await?;
            let mut expired = 0;
            for step in due {
                self.check_running(stop)?;
                if let Err(error) = self.store.expire_approval_timeout(step.id, step.execution_id).await {
                    tracing::warn!(target: "gobby.workflows", step_execution_id = step.id, error_class = error.class().as_str(), "approval expiry row was not applied");
                    continue;
                }
                expired += 1;
                // A drain stops the next row. This row has committed and still needs child closure.
                if let Err(error) = self.close_child(step.execution_id, at, sink).await {
                    tracing::warn!(target: "gobby.workflows", execution_id = %step.execution_id, error_class = error_class(&error), "could not close expired pipeline child");
                }
            }
            Ok(expired)
        }).await
    }

    /// Close children of interrupted runs and recheck incomplete approval-expiry cleanup.
    pub(super) async fn recover_closed_children(
        &self,
        cutoff: DateTime<Utc>,
        machine: Uuid,
        sink: &StatusSink,
    ) -> Result<u64> {
        self.fenced(async {
            let statuses = TERMINAL_OWNER_STATUSES.as_slice();
            let candidates = self.lease.pool().get().await?.query(
                CLOSED_PIPELINE_CHILDREN,
                &[&cutoff, &machine, &statuses, &None::<Uuid>, &None::<Uuid>],
            ).await?;
            let lock_candidate = format!("{CLOSED_PIPELINE_CHILDREN} FOR NO KEY UPDATE OF s FOR SHARE OF pe");
            let mut closed = 0;
            for row in candidates {
                self.check_running(None)?;
                let execution: Uuid = row.try_get(0)?;
                let session_id: Uuid = row.try_get(1)?;
                let result: Result<bool> = self.lease.pool().transaction(None, async |tx| {
                    tx.acquire_lock(&SessionVariableMutation { session_id }).await?;
                    if tx.query_opt(
                        &lock_candidate,
                        &[&cutoff, &machine, &statuses, &execution, &session_id],
                    ).await?.is_none() {
                        return Ok(false);
                    }
                    update_status_in(tx, session_id, "deleted", None, Arc::clone(sink)).await?;
                    Ok(true)
                }).await;
                match result {
                    Ok(true) => closed += 1,
                    Ok(false) => (),
                    Err(error) => tracing::warn!(target: "gobby.workflows", execution_id = %execution,
                        error_class = error_class(&error), "could not close recovered pipeline child"),
                }
            }
            Ok(closed)
        }).await
    }

    pub(super) async fn close_child(
        &self,
        execution: Uuid,
        at: DateTime<Utc>,
        sink: &StatusSink,
    ) -> Result<()> {
        let external_id = format!("pipeline-{execution}");
        self.lease.pool().transaction(None, async |tx| {
            let Some(candidate) = tx.query_opt(
                "SELECT s.id FROM sessions s
                 JOIN pipeline_executions pe ON pe.session_id = s.id AND pe.project_id = s.project_id
                 WHERE pe.id = $1 AND s.external_id = $2 AND s.source = 'pipeline'
                   AND s.session_type = 'terminal' AND s.status = ANY($3)",
                &[&execution, &external_id, &&TERMINAL_OWNER_STATUSES[..]],
            ).await? else {
                return Ok(());
            };
            let session_id = candidate.try_get(0)?;
            tx.acquire_lock(&SessionVariableMutation { session_id }).await?;
            let still_live = tx.query_opt(
                "SELECT 1 FROM sessions s
                 JOIN pipeline_executions pe ON pe.session_id = s.id AND pe.project_id = s.project_id
                 WHERE s.id = $1 AND pe.id = $2 AND s.external_id = $3 AND s.source = 'pipeline'
                   AND s.session_type = 'terminal' AND s.status = ANY($4)
                 FOR NO KEY UPDATE OF s FOR SHARE OF pe",
                &[&session_id, &execution, &external_id, &&TERMINAL_OWNER_STATUSES[..]],
            ).await?.is_some();
            if still_live {
                update_status_in(tx, session_id, "deleted", Some(at), Arc::clone(sink)).await?;
            }
            Ok(())
        }).await
    }

    pub(super) async fn heartbeat(
        &self,
        at: DateTime<Utc>,
        stop: Option<&NativeStop>,
        telemetry: &Telemetry,
    ) -> Result<HeartbeatPass> {
        self.fenced(async {
            let mut pass = HeartbeatPass::default();
            self.check_running(stop)?;
            match self.store.get_stalled_executions_at(STALL_SECONDS, at).await {
                Ok(stalled) => {
                    for execution in stalled {
                        self.check_running(stop)?;
                        match self.handle_stalled(&execution).await {
                            Ok(failed) => pass.stalled_failed += record_outcome(telemetry, "failed", failed),
                            Err(error) => tracing::warn!(target: "gobby.workflows", execution_id = %execution.id, error_class = error_class(&error), "could not repair stalled execution"),
                        }
                    }
                }
                Err(error) => tracing::warn!(target: "gobby.workflows", error_class = error.class().as_str(), "could not scan stalled executions"),
            }
            self.check_running(stop)?;
            match self.claim_candidates().await {
                Ok(candidates) => {
                    pass.stale_task_candidates = candidates.len();
                    for (task_id, owner) in candidates {
                        self.check_running(stop)?;
                        match release_stale_pipeline_claim(self.lease.pool(), task_id, owner, at).await {
                            Ok(recovered) => pass.stale_tasks_recovered += record_outcome(telemetry, "recovered", recovered),
                            Err(_) => tracing::warn!(target: "gobby.workflows", %task_id, error_class = DomainErrorClass::Internal.as_str(), "could not recover a stale pipeline claim"),
                        }
                    }
                }
                Err(error) => tracing::warn!(target: "gobby.workflows", error_class = error_class(&error), "could not scan pipeline claims"),
            }
            self.check_running(stop)?;
            pass.running = self.store.count_executions(Some(ExecutionStatus::Running), ExecutionFilter::default()).await?.try_into()?;
            Ok(pass)
        }).await
    }

    async fn handle_stalled(&self, execution: &PipelineExecution) -> Result<bool> {
        let message = if execution.status == ExecutionStatus::Pending {
            Some("Heartbeat: pipeline execution never started")
        } else {
            let Some(session_id) = execution.session_id else {
                return Ok(false);
            };
            (!self.execution_owner_is_live(session_id).await?)
                .then_some("Heartbeat: execution stalled with no alive agents")
        };
        let status = if message.is_some() {
            ExecutionStatus::Failed
        } else {
            ExecutionStatus::Running
        };
        let outputs = message.map(|error| json!({"error": error}).to_string());
        let updated = self
            .store
            .update_stalled_execution_status(
                execution.id,
                status,
                execution.status,
                execution.updated_at,
                outputs.as_deref(),
                message,
            )
            .await?;
        Ok(updated.is_some() && status == ExecutionStatus::Failed)
    }

    async fn execution_owner_is_live(&self, session_id: Uuid) -> Result<bool> {
        let row = self.lease.pool().get().await?.query_one(
            "SELECT s.status, s.agent_depth, EXISTS (
                 SELECT 1 FROM agent_runs WHERE parent_session_id = $1 AND status IN ('pending', 'running')
             ) FROM (SELECT $1::uuid AS id) owner LEFT JOIN sessions s ON s.id = owner.id",
            &[&session_id],
        ).await?;
        let status = row.try_get(0)?;
        let depth: Option<i32> = row.try_get(1)?;
        let active_children: bool = row.try_get(2)?;
        Ok(active_children || pipeline_session_is_live(status, depth.unwrap_or_default()))
    }

    async fn claim_candidates(&self) -> Result<Vec<(Uuid, Uuid)>> {
        let rows = self
            .lease
            .pool()
            .get()
            .await?
            .query(
                "SELECT id, claimed_by_session_id FROM (
                 SELECT id, claimed_by_session_id, escalated_at, is_escalated
                 FROM tasks WHERE closed_at IS NULL ORDER BY updated_at ASC, id LIMIT 100
             ) oldest WHERE claimed_by_session_id IS NOT NULL
               AND escalated_at IS NULL AND is_escalated IS NOT TRUE",
                &[],
            )
            .await
            .context("scan the oldest open tasks for pipeline claims")?;
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }

    #[cfg(test)]
    pub(super) async fn recover_stale_claim(
        &self,
        task_id: Uuid,
        owner: Uuid,
        at: DateTime<Utc>,
    ) -> Result<bool> {
        self.fenced(async {
            Ok(release_stale_pipeline_claim(self.lease.pool(), task_id, owner, at).await?)
        })
        .await
    }
}

fn record_outcome(telemetry: &Telemetry, outcome: &str, changed: bool) -> u64 {
    let amount = u64::from(changed);
    if amount > 0 {
        telemetry.inc_counter(
            "automation_events_total",
            &[("component", "pipeline-heartbeat"), ("outcome", outcome)],
            amount,
        );
    }
    amount
}

fn error_class(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<DomainError>()
        .map_or(DomainErrorClass::Internal, DomainError::class)
        .as_str()
}
