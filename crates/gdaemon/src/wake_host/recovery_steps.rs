//! Native startup ownership for the two restart reconciliation slots.

use std::sync::Arc;

use gobby_agents::runs::{RunReadError, restart};
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRegistry, RecoverySlot, StepInput, StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use super::NativeAttentionHost;

const FAMILY: &str = "agents";

pub(crate) fn restart_reconciliation_cut(_ctx: &FamilyContext) -> bool {
    // The agents cut also needs the native hook barrier, completion and relaunch ports.
    false
}

pub(crate) fn install_restart_reconciliation(extensions: &Extensions) {
    let (Some(registry), Some(host)) = (
        extensions.get::<RecoveryRegistry>(),
        extensions.get::<NativeAttentionHost>(),
    ) else {
        return;
    };
    for slot in [
        RecoverySlot::AgentRunReconciliation,
        RecoverySlot::RestartSessionReconciliation,
    ] {
        if let Err(error) = registry.register(
            FAMILY,
            slot,
            StepTiming::EveryStart,
            Arc::new(RestartStep {
                host: Arc::clone(&host),
                slot,
            }),
        ) {
            tracing::warn!(target: "gobby.agents", slot = slot.name(), ?error, "Native restart reconciliation could not register");
        }
    }
}

struct RestartStep {
    host: Arc<NativeAttentionHost>,
    slot: RecoverySlot,
}

impl NativeRecoveryStep for RestartStep {
    fn run<'a>(
        &'a self,
        _: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            let Some(outcome) = input
                .outcome
                .filter(|_| input.barrier_complete == Some(true))
            else {
                return Ok(StepOutput::Done);
            };
            if self.slot == RecoverySlot::AgentRunReconciliation {
                let excluded = barrier_ids(&outcome.queued_run_ids)?;
                self.host
                    .reconcile_restart_runs(None, &excluded)
                    .await
                    .map_err(|_| HookError::Ordinary {
                        message: "Native agent run restart reconciliation failed".to_owned(),
                    })?;
            } else if outcome.session_recovery_safe {
                let excluded = barrier_ids(&outcome.excluded_session_ids)?;
                self.host
                    .sweep_restart_sessions(input.restart_horizon_ms, &excluded)
                    .await
                    .map_err(|_| HookError::Ordinary {
                        message: "Native session restart reconciliation failed".to_owned(),
                    })?;
            }
            Ok(StepOutput::Done)
        })
    }
}

/// Every ID protects a row from reconciliation, so one unreadable ID refuses the whole list.
pub(crate) fn barrier_ids(values: &[String]) -> Result<Vec<Uuid>, HookError> {
    values
        .iter()
        .map(|id| Uuid::parse_str(id))
        .collect::<Result<_, _>>()
        .map_err(|_| HookError::Ordinary {
            message: "The hook barrier returned an unreadable ID".to_owned(),
        })
}

impl NativeAttentionHost {
    pub(crate) async fn fenced_restart_runs(&self) -> Result<Vec<Uuid>, RunReadError> {
        let fence =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        let mut cursor = self.restart_run_cursor.lock().await;
        let after = cursor
            .as_ref()
            .filter(|(source, _)| source.is_current())
            .map(|(_, after)| *after);
        fence.with_current_binding(&self.pool, || ())?;
        let (mut ids, mut last) = restart::fenced_runs(&self.pool, self.machine_id, after).await?;
        if last.is_none() && after.is_some() {
            (ids, last) = restart::fenced_runs(&self.pool, self.machine_id, None).await?;
        }
        // Capture advances even if classification later excludes or defers this page.
        fence.with_current_binding(&self.pool, || {
            *cursor = last.map(|last| (fence.clone(), last));
        })?;
        Ok(ids)
    }

    pub(crate) async fn reconcile_restart_runs(
        &self,
        selected: Option<&[Uuid]>,
        excluded: &[Uuid],
    ) -> Result<u64, RunReadError> {
        restart::reconcile(&self.pool, self.machine_id, &self.sink, selected, excluded).await
    }
}
