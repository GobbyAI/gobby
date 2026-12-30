//! Dormant provider-specific recovery for the transcript watchdog.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::tail_cursor::{WatchdogActivity, WatchdogSnapshot};
use gobby_terminals::write::verified_submit::VerifiedWriteGuard;
use gobby_terminals::write::{
    Coordinator, Kind, Origin, Outcome, SequenceRequest, SequenceStep, Step,
};
use gobby_terminals::write_api::Fence;
use uuid::Uuid;

use super::{Applied, Failure, NativeRecovery, Retry, allows_composer, record_reprompt};
use crate::attention::AttentionStore;
use crate::host::{ComposerActivity, ComposerState};
use crate::idle_activity::session_activity;
use crate::runs::RunStatus;
use crate::session_port::{AgentRunLookup, recover_agent_run};
use crate::termination_execution::finish_idle_run;
use crate::turn::TurnEvidence;
use crate::turn::provider_failure::{ProviderFailure, record_provider_failure};

const QUOTA_FRESHNESS: TimeDelta = TimeDelta::seconds(900);
const REASONING_CONTINUATION: &str = "Gobby watchdog interrupted a long idle reasoning turn with no workflow progress. \
     Continue from the current task context, avoid redoing completed analysis, finish the \
     required Gobby lifecycle MCP transition, then call end_agent_run.";

/// Requested effects carry only classified evidence and fixed data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderAction {
    RepromptCapacity,
    FailCapacity,
    FailCapacityDelivery,
    WaitForInteractiveComposer { error_line: usize },
    BlockInteractiveCapacity,
    InterruptReasoning { settle: Duration },
    Complete,
    FailQuota,
    FailProvider,
}

#[derive(Clone, Copy)]
pub enum Seat {
    Spawned { status: RunStatus },
    Interactive,
}

#[derive(Clone, Copy)]
pub struct ProviderObservation<'a> {
    pub seat: Seat,
    pub source: &'a str,
    pub transcript: &'a Path,
    pub snapshot: Option<&'a WatchdogSnapshot>,
    /// Exact capacity banner confirmed by the provider's pane detector.
    pub pane_capacity: bool,
    pub pane_active: bool,
    pub parked: bool,
    pub focused: bool,
    pub live_turn: bool,
    pub composer: Option<&'a ComposerActivity>,
    pub stale: bool,
    pub work_finished: bool,
    pub now: DateTime<Utc>,
    /// The later of run creation and the start of the terminal attempt.
    pub attempt_not_before: DateTime<Utc>,
    pub max_reprompt_attempts: usize,
    /// Configured settle time when enabled and due under the idle retry policy.
    pub reasoning_settle: Option<Duration>,
}

#[derive(Default)]
struct Capacity {
    transcript: PathBuf,
    last_handled: Option<usize>,
    last_failed_delivery: Option<usize>,
    reset_at_output: Option<usize>,
    reprompts: usize,
    failed_deliveries: usize,
}

/// One recovery state per live spawned run or standalone session.
#[derive(Default)]
pub struct ProviderRecovery {
    capacity: Option<Capacity>,
}

impl ProviderRecovery {
    /// The effect owner rechecks the same evidence and eligibility before acting.
    /// For interactive capacity, it clears the matching composer-wait item when
    /// the transcript error is superseded or a retry is delivered.
    pub async fn recover(
        &mut self,
        observed: ProviderObservation<'_>,
        mut apply: impl AsyncFnMut(ProviderAction) -> Applied,
    ) -> Option<ProviderAction> {
        let snapshot = observed.snapshot?;
        if observed.focused
            || observed.live_turn
            || matches!(observed.seat, Seat::Spawned { status } if status != RunStatus::Running)
        {
            return None;
        }
        if matches!(observed.seat, Seat::Spawned { .. })
            && let Some(action) = terminal_action(&observed, snapshot)
        {
            return acknowledged(action, apply(action).await);
        }
        if observed.parked {
            return None;
        }
        if observed.source == "codex" && observed.pane_capacity && snapshot.conclusive_capacity() {
            let line = snapshot.current_provider_error()?.event.line;
            return self
                .recover_capacity(&observed, line, snapshot.latest_model_output_line(), apply)
                .await;
        }
        let settle = observed.reasoning_settle?;
        if !matches!(observed.seat, Seat::Spawned { .. })
            || observed.source != "codex"
            || !observed.stale
            || snapshot.latest_activity_kind() != Some(WatchdogActivity::Reasoning)
            || snapshot.conclusive_completion()
            || !observed
                .composer
                .is_some_and(|composer| allows_composer(composer, false))
        {
            return None;
        }
        let action = ProviderAction::InterruptReasoning { settle };
        acknowledged(action, apply(action).await)
    }

    async fn recover_capacity(
        &mut self,
        observed: &ProviderObservation<'_>,
        line: usize,
        latest_output: Option<usize>,
        mut apply: impl AsyncFnMut(ProviderAction) -> Applied,
    ) -> Option<ProviderAction> {
        let interactive = matches!(observed.seat, Seat::Interactive);
        let state = self.capacity.get_or_insert_with(Capacity::default);
        if state.transcript != observed.transcript {
            *state = Capacity {
                transcript: observed.transcript.to_owned(),
                ..Capacity::default()
            };
        }
        if state.last_handled == Some(line) {
            return None;
        }
        if !observed
            .composer
            .is_some_and(|composer| allows_composer(composer, false))
        {
            if interactive
                && observed.composer.is_none_or(|composer| {
                    matches!(
                        composer.state,
                        ComposerState::Draft | ComposerState::Unknown
                    )
                })
            {
                let action = ProviderAction::WaitForInteractiveComposer { error_line: line };
                return acknowledged(action, apply(action).await);
            }
            return None;
        }
        let prior = if interactive {
            state.last_handled.max(state.last_failed_delivery)
        } else {
            state.last_handled
        };
        if let Some(output) = latest_output
            && prior.is_some_and(|last| output > last)
            && state.reset_at_output.is_none_or(|last| output > last)
        {
            state.reprompts = 0;
            if interactive {
                state.failed_deliveries = 0;
            }
            state.reset_at_output = Some(output);
        }
        let maximum = observed.max_reprompt_attempts;
        if state.reprompts < maximum && state.failed_deliveries < maximum {
            match apply(ProviderAction::RepromptCapacity).await {
                Applied::Refused => return None,
                Applied::Acknowledged => {
                    state.last_handled = Some(line);
                    state.last_failed_delivery = None;
                    state.reprompts += 1;
                    state.failed_deliveries = 0;
                    return Some(ProviderAction::RepromptCapacity);
                }
                Applied::Undelivered => {
                    state.last_failed_delivery = Some(line);
                    state.failed_deliveries += 1;
                    if state.failed_deliveries < maximum {
                        return None;
                    }
                }
            }
        }
        let action = if interactive {
            ProviderAction::BlockInteractiveCapacity
        } else if state.reprompts >= maximum {
            ProviderAction::FailCapacity
        } else {
            ProviderAction::FailCapacityDelivery
        };
        let applied = acknowledged(action, apply(action).await)?;
        state.last_handled = Some(line);
        Some(applied)
    }
}

fn terminal_action(
    observed: &ProviderObservation<'_>,
    snapshot: &WatchdogSnapshot,
) -> Option<ProviderAction> {
    if !snapshot.conclusive_terminal() {
        return None;
    }
    let error = snapshot.current_provider_error()?;
    let timestamp = error.event.timestamp?;
    if timestamp < observed.attempt_not_before {
        return None;
    }
    let quota = observed.source == "codex" && error.reason() == "usage_limit_exceeded";
    if quota {
        if observed.pane_active || observed.now - timestamp > QUOTA_FRESHNESS {
            return None;
        }
    } else if observed.parked {
        return None;
    }
    Some(if observed.work_finished {
        ProviderAction::Complete
    } else if quota {
        ProviderAction::FailQuota
    } else {
        ProviderAction::FailProvider
    })
}

fn acknowledged(action: ProviderAction, outcome: Applied) -> Option<ProviderAction> {
    (outcome == Applied::Acknowledged).then_some(action)
}

impl NativeRecovery<'_> {
    /// Dormant startup failure path for a verified Pending terminal attempt.
    pub async fn recover_startup_provider(
        &self,
        _attempt: &crate::capture::TerminalIncarnation,
        _observed: ProviderObservation<'_>,
        _still_eligible: impl AsyncFnMut() -> bool,
    ) -> Result<Option<ProviderAction>, crate::capture::StopFailure> {
        Ok(None)
    }

    /// Recover a spawned run via the shared terminalization path. The caller binds
    /// the current pane, transcript and composer to the action and preserves that
    /// eligibility through capture or terminal dispatch.
    pub async fn recover_provider(
        &self,
        state: &mut ProviderRecovery,
        mut observed: ProviderObservation<'_>,
        idle_timeout: Duration,
        mut still_eligible: impl AsyncFnMut(ProviderAction) -> bool,
        mut write: impl AsyncFnMut(ProviderAction) -> Applied,
    ) -> Option<ProviderAction> {
        let session = self.run.child_session_id?;
        let pool = self.execution.pool;
        let machine = self.execution.machine_id;
        if self.run.machine_id != machine || !matches!(observed.seat, Seat::Spawned { .. }) {
            return None;
        }
        observed.seat = Seat::Spawned {
            status: self.run.status,
        };
        let applied = state
            .recover(observed, async |action| {
                let lookup = recover_agent_run(pool, machine, session, Some(self.run.id)).await;
                if !matches!(lookup, AgentRunLookup::Found(run) if run.id == self.run.id)
                    || matches!(action, ProviderAction::InterruptReasoning { .. })
                        && !session_activity(
                            pool,
                            self.pulse,
                            machine,
                            session,
                            idle_timeout,
                            Utc::now(),
                        )
                        .await
                        .is_ok_and(|activity| activity.stale && !activity.recent)
                    || !still_eligible(action).await
                {
                    return Applied::Refused;
                }
                let failure = match action {
                    ProviderAction::RepromptCapacity
                    | ProviderAction::InterruptReasoning { .. } => return write(action).await,
                    ProviderAction::Complete => None,
                    ProviderAction::FailCapacity => Some(Failure::ProviderCapacity),
                    ProviderAction::FailCapacityDelivery => Some(Failure::UndeliverableReprompt),
                    ProviderAction::FailQuota => Some(Failure::ProviderQuota),
                    ProviderAction::FailProvider => Some(Failure::TerminalProvider),
                    ProviderAction::WaitForInteractiveComposer { .. }
                    | ProviderAction::BlockInteractiveCapacity => return Applied::Refused,
                };
                match finish_idle_run(self.execution, self.run, failure).await {
                    Ok(Ok(ended)) if ended.ended_here => Applied::Acknowledged,
                    _ => Applied::Refused,
                }
            })
            .await?;
        tracing::info!(target: "gobby", run_id = %self.run.id, %session, action = ?applied, "provider watchdog recovery applied");
        let retry = match applied {
            ProviderAction::RepromptCapacity => Some(Retry::Capacity),
            ProviderAction::InterruptReasoning { .. } => Some(Retry::Reasoning),
            _ => None,
        };
        if let Some((retry, task)) = retry.zip(self.run.task_id) {
            record_reprompt(pool, task, self.run.id, session, retry).await;
        }
        Some(applied)
    }
}

/// Apply an interactive exhaustion decision to the observed turn generation.
/// The turn reducer writes the nonretryable provider failure and blocked
/// attention in its existing transaction.
pub async fn block_interactive_capacity(
    pool: &Pool,
    session: Uuid,
    generation: i64,
    status_sink: StatusSink,
) -> Applied {
    let evidence = TurnEvidence {
        source: "codex.pane".into(),
        generation: Some(generation),
        provider_turn_key: None,
        request_id: None,
        cursor: None,
        event_time: Utc::now(),
    };
    let failure = ProviderFailure {
        error_type: "capacity",
        message: "Provider at capacity",
        retryable: false,
        max_resumes: 0,
    };
    match record_provider_failure(pool, session, failure, evidence, status_sink).await {
        Ok(outcome) if outcome.applied => Applied::Acknowledged,
        _ => Applied::Refused,
    }
}

#[derive(Clone, Copy)]
pub struct CapacityEpisode {
    pub generation: i64,
    pub error_line: usize,
    pub observed_at: DateTime<Utc>,
}

impl CapacityEpisode {
    /// Bind composer attention to the exact observed error and turn.
    pub async fn sync_composer_wait(
        self,
        _pool: &Pool,
        _attention: &AttentionStore,
        _session: Uuid,
        _waiting: bool,
    ) -> Result<bool, gobby_core::domain_error::DomainError> {
        Ok(false)
    }
}

/// Execute one guarded interrupt, settle, continuation and submit sequence.
/// The coordinator checks the supplied authority fence before each dispatch.
/// The caller separately binds terminal, turn and composer eligibility.
pub async fn interrupt_reasoning(
    coordinator: &Coordinator,
    terminal: Uuid,
    run: Uuid,
    fence: Fence,
    settle: Duration,
    _guard: &dyn VerifiedWriteGuard,
) -> Applied {
    let mut steps = Vec::with_capacity(4);
    steps.push(sequence_write(Kind::Key, "ctrl_c"));
    if !settle.is_zero() {
        steps.push(SequenceStep::Delay(settle));
    }
    steps.push(sequence_write(Kind::Text, REASONING_CONTINUATION));
    steps.push(sequence_write(Kind::Key, "enter"));
    let report = coordinator
        .run_sequence(SequenceRequest {
            terminal_id: terminal,
            action_key: format!("reasoning-interrupt:{run}"),
            origin: Origin::Automatic,
            lease: None,
            latch: true,
            steps,
            fence: Some(fence),
        })
        .await;
    match report.result {
        Ok(Outcome::Delivered) => Applied::Acknowledged,
        Ok(Outcome::Uncertain { .. }) => Applied::Undelivered,
        _ => Applied::Refused,
    }
}

fn sequence_write(kind: Kind, payload: &str) -> SequenceStep {
    SequenceStep::Write(Step {
        kind,
        payload: payload.into(),
        submit: false,
    })
}
