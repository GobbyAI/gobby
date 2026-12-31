use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::attention::{AttentionStore, AttentionTransition};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::{FamilyContext, lifecycle::HookError};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRefused, RecoveryRegistry, RecoverySlot, StepInput, StepOutput,
    StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_pipelines::runs::RunControl;
use serde_json::json;
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::periodic::natives::recover_closed_pipeline_children;

pub(crate) const FAMILY: &str = "pipelines";
/// Move this cut with the pipeline family's compiled route default.
pub(crate) const CUT_ACTIVE: bool = false;

pub(crate) fn cut_active(_context: &FamilyContext) -> bool {
    CUT_ACTIVE
}

pub(super) fn register(
    registry: &RecoveryRegistry,
    pool: Arc<Pool>,
    control: Arc<RunControl>,
    attention: Arc<AttentionStore>,
    machine: Uuid,
    cutoff: DateTime<Utc>,
) -> Result<(), RecoveryRefused> {
    registry.register(
        FAMILY,
        RecoverySlot::PipelineRecovery,
        // Account for the hold slot on each worker generation while keeping the sweep
        // once per daemon process. The registry disallows OncePerProcess for hold slots.
        StepTiming::EveryStart,
        Arc::new(Recover {
            pool,
            control,
            attention,
            machine,
            cutoff,
            settled: OnceCell::new(),
        }),
    )
}

struct Recover {
    pool: Arc<Pool>,
    control: Arc<RunControl>,
    attention: Arc<AttentionStore>,
    machine: Uuid,
    cutoff: DateTime<Utc>,
    settled: OnceCell<()>,
}

impl NativeRecoveryStep for Recover {
    fn run<'a>(
        &'a self,
        context: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            if input.barrier_complete != Some(true) {
                return Err(startup_error(
                    "Pipeline recovery requires a complete hook replay barrier",
                ));
            }
            self.settled.get_or_try_init(|| self.sweep(context)).await?;
            Ok(StepOutput::Done)
        })
    }
}

impl Recover {
    async fn sweep(&self, context: &FamilyContext) -> Result<(), HookError> {
        let sink = gobby_sessions::status_sink(context);
        let lease = self.pool.effective_capture();
        let fence = lease
            .write_fence_for(&self.pool)
            .map_err(|_| startup_error("Pipeline recovery lost its lease"))?;
        lease
            .clone()
            .scope(async {
                let approvals = recover_approval_continuations(
                    &self.pool,
                    &self.control,
                    &self.attention,
                    self.cutoff,
                )
                .await
                .map_err(|_| startup_error("Pipeline approval recovery could not complete"));
                let runs = self
                    .control
                    .recover_previous_runs(self.cutoff)
                    .await
                    .map_err(|_| startup_error("Pipeline run recovery could not complete"));
                let children = recover_closed_pipeline_children(
                    Arc::clone(&self.pool),
                    &fence,
                    self.cutoff,
                    self.machine,
                    &sink,
                )
                .await
                .map_err(|_| startup_error("Pipeline children could not be recovered"));
                check_lease(&lease)
                    .map_err(|_| startup_error("Pipeline recovery lost its lease"))?;
                approvals.and(runs).and(children)
            })
            .await
    }
}

fn startup_error(message: &str) -> HookError {
    HookError::Ordinary {
        message: message.to_owned(),
    }
}

/// Recover approved continuations through the runtime's shared controller.
pub async fn recover_approval_continuations(
    pool: &Pool,
    control: &RunControl,
    attention: &AttentionStore,
    cutoff: DateTime<Utc>,
) -> Result<(), DomainError> {
    let lease = pool.effective_capture();
    lease
        .clone()
        .scope(async {
            check_lease(&lease)?;
            let mut attention_error = None;
            for id in control.approval_recovery_candidates(cutoff).await? {
                check_lease(&lease)?;
                let recovered = match control.recover_approved(id, cutoff).await {
                    Ok(false) => continue,
                    Ok(true) => true,
                    Err(_) => false,
                };
                check_lease(&lease)?;
                let entry_id = format!("pipeline-approval-recovery:{id}");
                let payload = json!({"execution_id": id});
                let transition = if recovered {
                    AttentionTransition {
                        entry_id: &entry_id,
                        expected_fingerprint: Some(&entry_id),
                        ..Default::default()
                    }
                } else {
                    AttentionTransition {
                        entry_id: &entry_id,
                        state: Some("blocked"),
                        reason: Some("Pipeline approval could not be recovered"),
                        kind: Some("actionable"),
                        fingerprint: Some(&entry_id),
                        payload: Some(&payload),
                        ..Default::default()
                    }
                };
                if let Err(error) = attention.transition(transition).await {
                    attention_error.get_or_insert(error);
                }
            }
            check_lease(&lease)?;
            attention_error.map_or(Ok(()), Err)
        })
        .await
}

fn check_lease(lease: &FenceCapture) -> Result<(), DomainError> {
    if lease.is_current() && !lease.refused() {
        return Ok(());
    }
    lease.note_refused();
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Pipeline runtime lease is no longer active",
    ))
}
