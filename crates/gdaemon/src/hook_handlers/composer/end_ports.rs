use gobby_agents::{
    clear_identity::{OperatorIdentityResetScope, reset_operator_identity},
    runs::completion::CompletionDelivery,
    session_end_decision::{SessionEndAction, SessionEndDecision},
    spawned_clear::{ClearedSession, schedule_spawned_clear},
    termination::{EndedRunAction, SandboxViolations},
};
use std::time::{Duration, Instant};

use gobby_core::{
    domain_error::{DomainError, DomainErrorClass},
    postgres_pool::{Pool, TransactionError},
    route_family::BoxFut,
};
use gobby_ingress::{
    handlers::session_end::SessionEndStatus, seams::HandlerError,
    sessions::managed::AdmittedSessionEndRun,
};
use gobby_sessions::{
    end_status::{EndDisposition, EndStatusOutcome},
    mutate::StatusSink,
    processor::Processor,
};
use uuid::Uuid;

use super::provider_recovery::{WakeBinding, still_admitted};
use crate::{
    hook_handlers::{
        session_end::{
            SessionEndBinding, SessionEndPorts, SessionEndStep, SessionEndTerminal, SessionEndWrite,
        },
        shell_receipts::{ShellReceiptOwner, ShellWriteLedger},
    },
    hook_session_end::{
        OwnerScopedSessionEndStatus, ScopedSessionEndStatus, SessionEndReleases, SessionEndScope,
        SessionEndTermination, terminate_admitted_session_end, unregister_session_end_processor,
    },
};

pub trait EndServices: Sync {
    fn apply<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
    fn attested_turns<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>>;
    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError>;
    fn live_terminal<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>>;
    fn admit_run<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>>;
    /// How the admitted run settles. An error ends no run.
    fn decision<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        run_id: Uuid,
        attested_turns: Option<u32>,
    ) -> BoxFut<'a, Result<EndDecision, EndDecisionError>>;
    /// When a queued end stops waiting for the transcript, so that its replay can still settle the
    /// run. A direct end has none.
    fn wait_cutoff(&self) -> Option<Instant> {
        None
    }
    /// End the session's speech without waiting for it.
    fn release_speech(&self, _session: Uuid) {}
}

/// The decided settlement of one admitted run, with the facts read before the run is locked.
pub struct EndDecision {
    pub decision: SessionEndDecision,
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals another owner still holds. An uncertain answer is an error, never a guess.
    pub held_terminals: Vec<Uuid>,
}

#[derive(Debug, thiserror::Error)]
pub enum EndDecisionError {
    #[error("the stored step workflow is invalid")]
    InvalidStepSnapshot,
    #[error("the session-end lane could not decide how the run ended")]
    Unavailable,
}

impl EndDecisionError {
    pub(crate) fn handler(self) -> HandlerError {
        HandlerError::SeamUnavailable {
            message: Self::Unavailable.to_string(),
        }
    }
}

pub struct EndRun<'a> {
    pub admission: AdmittedSessionEndRun,
    pub delivery: &'a dyn CompletionDelivery,
    pub releases: &'a dyn SessionEndReleases,
}

pub struct NativeEnd<'a, L> {
    pub pool: &'a Pool,
    pub status: &'a StatusSink,
    pub processor: &'a Processor,
    pub services: &'a dyn EndServices,
    /// Unbound, a graceful end settles nothing.
    pub receipts: Option<&'a ShellReceiptOwner<L>>,
    pub binding: Option<(WakeBinding<'a>, SessionEndBinding)>,
}

impl<L> NativeEnd<'_, L> {
    async fn admitted(
        &self,
    ) -> Result<Option<(WakeBinding<'_>, &SessionEndBinding)>, HandlerError> {
        let Some((owner, binding)) = &self.binding else {
            return Ok(None);
        };
        let current = still_admitted(self.pool, *owner)
            .await
            .map_err(|_| unavailable())?;
        Ok(current.then_some((*owner, binding)))
    }
}

impl<L: ShellWriteLedger + Sync> SessionEndPorts for NativeEnd<'_, L> {
    fn binding(&self) -> Option<&SessionEndBinding> {
        self.binding.as_ref().map(|(_, binding)| binding)
    }

    fn apply<'a>(&'a self, step: SessionEndStep<'a>) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let Some((owner, binding)) = self.admitted().await? else {
                return Ok(());
            };
            let scope = SessionEndScope {
                machine_id: owner.scope.machine_id,
                project_id: owner.scope.project_id,
            };
            let session_id = owner.session;
            match step {
                SessionEndStep::UnregisterProcessor => {
                    unregister_session_end_processor(self.processor, session_id);
                    self.services.release_speech(session_id);
                }
                SessionEndStep::CancelSpawnedClear => {
                    schedule_spawned_clear(
                        self.pool,
                        &ClearedSession {
                            id: session_id,
                            machine_id: scope.machine_id,
                            project_id: scope.project_id,
                            source: owner.source,
                            external_id: owner.external_id,
                            session_type: &binding.session_type,
                            status: binding.previous_status.as_deref(),
                        },
                    )
                    .await
                    .map_err(|_| unavailable())?;
                }
                SessionEndStep::ResetOperatorIdentity => {
                    reset_operator_identity(
                        self.pool,
                        OperatorIdentityResetScope {
                            session_id,
                            machine_id: scope.machine_id,
                            project_id: scope.project_id,
                        },
                    )
                    .await
                    .map_err(|_| unavailable())?;
                }
                SessionEndStep::SettleGracefulOwner => {
                    if let Some(receipts) = self.receipts {
                        receipts
                            .settle_graceful_owner(&session_id)
                            .await
                            .map_err(|_| unavailable())?;
                    }
                }
                SessionEndStep::CompleteAdmittedRun { attested_turns } => {
                    let run = self
                        .services
                        .admit_run(owner)
                        .await?
                        .filter(|run| run.admission.session_id() == session_id)
                        .ok_or_else(unavailable)?;
                    let cutoff = self.services.wait_cutoff();
                    flush_before_decision(self.processor, session_id, cutoff).await;
                    let EndDecision {
                        decision,
                        sandbox_violations,
                        held_terminals,
                    } = self
                        .services
                        .decision(owner, run.admission.run_id(), attested_turns)
                        .await
                        .map_err(EndDecisionError::handler)?;
                    let action = match &decision.action {
                        SessionEndAction::Complete => EndedRunAction::Complete,
                        SessionEndAction::Fail { reason } => EndedRunAction::Fail { reason },
                    };
                    terminate_admitted_session_end(
                        self.pool,
                        run.delivery,
                        self.status.clone(),
                        run.admission,
                        SessionEndTermination {
                            action,
                            result: Some(&decision.result),
                            tool_calls_count: decision.tool_calls_count,
                            turns_used: decision.turns_used,
                            sandbox_violations,
                            held_terminals: &held_terminals,
                        },
                        run.releases,
                    )
                    .await
                    .map_err(|_| unavailable())?;
                }
                _ => self.services.apply(owner, step).await?,
            }
            Ok(())
        })
    }

    fn write_status(
        &self,
        status: SessionEndStatus,
        spawned_clear: bool,
    ) -> BoxFut<'_, Result<SessionEndWrite, HandlerError>> {
        Box::pin(async move {
            let Some((owner, binding)) = self.admitted().await? else {
                return Ok(SessionEndWrite::NotFoundInScope);
            };
            let scope = SessionEndScope {
                machine_id: owner.scope.machine_id,
                project_id: owner.scope.project_id,
            };
            let disposition = match status {
                SessionEndStatus::AwaitingHandoff => EndDisposition::Compact,
                SessionEndStatus::Idle
                | SessionEndStatus::Paused
                | SessionEndStatus::Interrupted => EndDisposition::Idle,
                SessionEndStatus::Expired
                    if spawned_clear
                        && binding.previous_status.as_deref() == Some("awaiting_handoff") =>
                {
                    EndDisposition::SpawnedClear
                }
                SessionEndStatus::Expired => EndDisposition::Ordinary,
            };
            let written = OwnerScopedSessionEndStatus::new(self.pool, self.status.clone())
                .write(scope, owner.session, disposition)
                .await;
            let written = match written {
                Ok(written) => written,
                Err(error) if timed_out(&error) => return Ok(SessionEndWrite::TimedOut),
                Err(_) => return Err(unavailable()),
            };
            Ok(match written {
                EndStatusOutcome::Applied(row) => SessionEndWrite::Applied {
                    expired: row.status.as_deref() == Some("expired"),
                },
                EndStatusOutcome::Unchanged(_) => SessionEndWrite::Unchanged,
                EndStatusOutcome::AwaitingHandoff => SessionEndWrite::AwaitingHandoff,
                EndStatusOutcome::AlreadyTerminal => SessionEndWrite::AlreadyTerminal,
                EndStatusOutcome::NotFoundInScope => SessionEndWrite::NotFoundInScope,
            })
        })
    }

    fn attested_turns(&self) -> BoxFut<'_, Result<u32, HandlerError>> {
        Box::pin(async move {
            let (owner, _) = self.admitted().await?.ok_or_else(unavailable)?;
            self.services.attested_turns(owner).await
        })
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.services.workflow_cleanup_available()
    }

    fn live_terminal(&self) -> BoxFut<'_, Result<Option<SessionEndTerminal>, HandlerError>> {
        Box::pin(async move {
            let Some((owner, _)) = self.admitted().await? else {
                return Ok(None);
            };
            self.services.live_terminal(owner).await
        })
    }
}

/// The decision reads the transcript's counts, so the unread tail is processed first. As in
/// Python, a refused, failed or slow flush is only logged and the decision goes on. Before a
/// cutoff it takes at most half of the time left, so the count keeps the rest.
pub(crate) async fn flush_before_decision(
    processor: &Processor,
    session_id: Uuid,
    cutoff: Option<Instant>,
) {
    let bound = cutoff.map_or(FLUSH_BOUND, |cutoff| {
        FLUSH_BOUND.min(cutoff.saturating_duration_since(Instant::now()) / 2)
    });
    match tokio::time::timeout(bound, processor.flush(session_id)).await {
        Ok(Ok(result)) if result.flushed => {}
        Ok(Ok(_)) => tracing::warn!(%session_id, "SessionEnd flush was refused"),
        Ok(Err(_)) => tracing::warn!(%session_id, "SessionEnd flush failed"),
        Err(_) => tracing::warn!(%session_id, "SessionEnd flush timed out"),
    }
}

const FLUSH_BOUND: Duration = Duration::from_secs(5);

/// Whether the status write itself ran out of time, or its transaction around it.
fn timed_out(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<DomainError>()
        .is_some_and(|error| error.class() == DomainErrorClass::Unavailable)
        || error
            .downcast_ref::<TransactionError>()
            .is_some_and(TransactionError::timed_out)
}

fn unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "SessionEnd owner unavailable".into(),
    }
}
