//! Dormant provider-specific recovery for the transcript watchdog.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::tail_cursor::{WatchdogActivity, WatchdogSnapshot};
use gobby_terminals::write::verified_submit::VerifiedWriteGuard;
use gobby_terminals::write::{
    Coordinator, Kind, Origin, Outcome, SequenceRequest, SequenceStep, Step,
};
use gobby_terminals::write_api::Fence;
use serde_json::json;
use uuid::Uuid;

use super::{Applied, Failure, NativeRecovery, Retry, allows_composer, record_reprompt};
use crate::attention::{AttentionState, AttentionStore, AttentionTransition};
use crate::host::{ComposerActivity, ComposerState};
use crate::idle_activity::session_activity;
use crate::runs::{RunReadError, RunStatus};
use crate::session_port::{AgentRunLookup, recover_agent_run};
use crate::termination_execution::{ProviderEnding, finish_idle_run};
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
    composer_wait: Option<CapacityEpisode>,
}

impl ProviderRecovery {
    /// Apply standalone capacity recovery through the current turn's attention row.
    pub async fn recover_interactive_capacity(
        &mut self,
        observed: ProviderObservation<'_>,
        turn: InteractiveCapacityTurn<'_>,
        mut retry: impl AsyncFnMut() -> Applied,
    ) -> Result<Option<ProviderAction>, DomainError> {
        if !matches!(observed.seat, Seat::Interactive) {
            return Ok(None);
        }
        let Some(snapshot) = observed
            .snapshot
            .filter(|snapshot| snapshot.verified_for(observed.source, observed.transcript))
        else {
            return Ok(None);
        };
        let mut waiting = self.composer_wait;
        if let Some(previous) = waiting
            && (turn.generation != previous.generation
                || self.capacity.as_ref().is_some_and(|capacity| {
                    capacity.transcript == observed.transcript
                        && capacity.last_handled == Some(previous.error_line)
                })
                || snapshot
                    .latest_model_output_line()
                    .is_some_and(|line| line > previous.error_line))
        {
            previous
                .sync_composer_wait(turn.pool, turn.attention, turn.session, false)
                .await?;
            waiting = None;
        }
        let mut attention_failure = None;
        let action = self
            .recover(observed, async |action| {
                let result = match action {
                    ProviderAction::WaitForInteractiveComposer { error_line } => {
                        let Some(observed_at) = snapshot
                            .current_provider_error()
                            .and_then(|error| error.event.timestamp)
                        else {
                            return Applied::Refused;
                        };
                        let episode = CapacityEpisode {
                            generation: turn.generation,
                            error_line,
                            observed_at,
                        };
                        match episode
                            .sync_composer_wait(turn.pool, turn.attention, turn.session, true)
                            .await
                        {
                            Ok(true) => {
                                waiting = Some(episode);
                                Ok(Applied::Acknowledged)
                            }
                            Ok(false) => Ok(Applied::Refused),
                            Err(error) => Err(error),
                        }
                    }
                    ProviderAction::RepromptCapacity => {
                        let applied = retry().await;
                        if applied == Applied::Acknowledged
                            && let Some(episode) = waiting.take()
                            && let Err(error) = episode
                                .sync_composer_wait(turn.pool, turn.attention, turn.session, false)
                                .await
                        {
                            waiting = Some(episode);
                            attention_failure = Some(error);
                        }
                        Ok(applied)
                    }
                    ProviderAction::BlockInteractiveCapacity => Ok(block_interactive_capacity(
                        turn.pool,
                        turn.session,
                        turn.generation,
                        turn.status_sink.clone(),
                    )
                    .await),
                    _ => Ok(Applied::Refused),
                };
                match result {
                    Ok(applied) => applied,
                    Err(error) => {
                        attention_failure = Some(error);
                        Applied::Refused
                    }
                }
            })
            .await;
        self.composer_wait = waiting;
        match attention_failure {
            Some(error) => Err(error),
            None => Ok(action),
        }
    }

    /// The effect owner rechecks the same evidence and eligibility before acting.
    /// For interactive capacity, it clears the matching composer-wait item when
    /// the transcript error is superseded or a retry is delivered.
    pub async fn recover(
        &mut self,
        observed: ProviderObservation<'_>,
        mut apply: impl AsyncFnMut(ProviderAction) -> Applied,
    ) -> Option<ProviderAction> {
        self.recover_admitted(observed, false, &mut apply).await
    }

    /// The bound spawned retry owns the guarded wipe; other seats keep the composer gate.
    pub async fn recover_with_submit(
        &mut self,
        observed: ProviderObservation<'_>,
        spawned: Option<&SpawnedCapacityRetry<'_>>,
        mut still_eligible: impl AsyncFnMut(ProviderAction) -> bool,
        mut apply: impl AsyncFnMut(ProviderAction) -> Applied,
    ) -> Option<ProviderAction> {
        let spawned = spawned.filter(|_| matches!(observed.seat, Seat::Spawned { .. }));
        let episode = SpawnedCapacityEpisode::from_observation(&observed);
        self.recover_admitted(observed, spawned.is_some(), async |action| {
            match (action, spawned) {
                (ProviderAction::RepromptCapacity, Some(spawned)) => {
                    let Some(episode) = episode.as_ref() else {
                        return Applied::Refused;
                    };
                    if !still_eligible(action).await {
                        return Applied::Refused;
                    }
                    spawned.submit(episode).await
                }
                _ => apply(action).await,
            }
        })
        .await
    }

    async fn recover_admitted(
        &mut self,
        observed: ProviderObservation<'_>,
        guarded_spawned: bool,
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
                .recover_capacity(
                    &observed,
                    line,
                    snapshot.latest_model_output_line(),
                    guarded_spawned,
                    apply,
                )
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
        guarded_spawned: bool,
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
        let composer_allowed = observed
            .composer
            .is_some_and(|composer| allows_composer(composer, false));
        if interactive && !composer_allowed {
            if observed.composer.is_none_or(|composer| {
                matches!(
                    composer.state,
                    ComposerState::Draft | ComposerState::Unknown
                )
            }) {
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
            let delivery = if composer_allowed || guarded_spawned {
                apply(ProviderAction::RepromptCapacity).await
            } else {
                return None;
            };
            match delivery {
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

/// Durable identities and stores for a standalone capacity-recovery attempt.
pub struct InteractiveCapacityTurn<'a> {
    pub pool: &'a Pool,
    pub attention: &'a AttentionStore,
    pub session: Uuid,
    pub generation: i64,
    pub status_sink: StatusSink,
}

/// The terminal host obtains write admission only after a spawned retry is selected.
pub trait SpawnedCapacityWriter: Send + Sync {
    fn submit_capacity<'a>(
        &'a self,
        run: Uuid,
        session: Uuid,
        terminal: Uuid,
        action_key: &'a str,
        episode: &'a SpawnedCapacityEpisode<'_>,
    ) -> BoxFut<'a, Applied>;
}

/// Evidence for exactly the verified Codex turn that authorized a capacity retry.
pub struct SpawnedCapacityEpisode<'a> {
    pub transcript: &'a Path,
    snapshot: &'a WatchdogSnapshot,
}

impl<'a> SpawnedCapacityEpisode<'a> {
    pub fn from_observation(observed: &ProviderObservation<'a>) -> Option<Self> {
        let snapshot = observed.snapshot?;
        (observed.source == "codex"
            && observed.pane_capacity
            && snapshot.verified_for(observed.source, observed.transcript)
            && snapshot.conclusive_capacity()
            && snapshot.current_provider_error().is_some())
        .then_some(Self {
            transcript: observed.transcript,
            snapshot,
        })
    }

    pub fn matches(&self, current: &WatchdogSnapshot) -> bool {
        self.snapshot.same_capacity_episode(current)
    }
}

/// Identity of one spawned retry, including the key reused after an uncertain write.
pub struct SpawnedCapacityRetry<'a> {
    pub writer: &'a dyn SpawnedCapacityWriter,
    pub run: Uuid,
    pub session: Uuid,
    pub terminal: Uuid,
    pub action_key: &'a str,
}

impl SpawnedCapacityRetry<'_> {
    async fn submit(&self, episode: &SpawnedCapacityEpisode<'_>) -> Applied {
        self.writer
            .submit_capacity(
                self.run,
                self.session,
                self.terminal,
                self.action_key,
                episode,
            )
            .await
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
    if timestamp < observed.attempt_not_before || timestamp > observed.now {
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

/// The early terminal-provider part of an idle scan. This does not admit a retry.
pub fn verified_terminal_action(observed: &ProviderObservation<'_>) -> Option<ProviderAction> {
    let snapshot = observed.snapshot?;
    if observed.focused
        || observed.live_turn
        || !matches!(
            observed.seat,
            Seat::Spawned {
                status: RunStatus::Running
            }
        )
        || !snapshot.verified_for(observed.source, observed.transcript)
    {
        return None;
    }
    terminal_action(observed, snapshot)
}

fn acknowledged(action: ProviderAction, outcome: Applied) -> Option<ProviderAction> {
    (outcome == Applied::Acknowledged).then_some(action)
}

impl NativeRecovery<'_> {
    /// Dormant startup failure path for a verified Pending terminal attempt.
    pub async fn recover_startup_provider(
        &self,
        attempt: &crate::capture::TerminalIncarnation,
        mut observed: ProviderObservation<'_>,
        mut still_eligible: impl AsyncFnMut() -> bool,
    ) -> Result<Option<ProviderAction>, crate::capture::StopFailure> {
        use crate::capture::StopFailure;

        let Some(session) = self.run.child_session_id else {
            return Ok(None);
        };
        let Some(path) = observed.transcript.to_str() else {
            return Ok(None);
        };
        let Some(snapshot) = observed.snapshot else {
            return Ok(None);
        };
        if self.run.status != RunStatus::Pending
            || self.run.machine_id != self.execution.machine_id
            || self.run.provider != observed.source
            || observed.focused
            || observed.live_turn
            || observed.parked
            || attempt.host_epoch.as_deref().is_none_or(str::is_empty)
            || !snapshot.verified_for(observed.source, observed.transcript)
        {
            return Ok(None);
        }
        let started = self
            .execution
            .pool
            .read_snapshot(async |tx| -> Result<_, RunReadError> {
                let row = tx
                    .query_opt(
                        "SELECT t.attempt_started_at
                 FROM terminals t
                 JOIN sessions s ON s.id = t.session_id
                 JOIN agent_runs r ON r.id = t.agent_run_id AND r.terminal_id = t.id
                 WHERE t.id = $1 AND t.attempt_generation = $2 AND t.host_epoch = $3
                   AND s.id = $4 AND s.source = $5 AND s.transcript_path = $6
                   AND r.id = $7 AND r.child_session_id = s.id AND r.status = 'pending'
                   AND t.machine_id = r.machine_id AND t.state IN ('pending', 'live')",
                        &[
                            &attempt.terminal_id,
                            &attempt.attempt_generation,
                            &attempt.host_epoch,
                            &session,
                            &observed.source,
                            &path,
                            &self.run.id,
                        ],
                    )
                    .await?;
                row.map(|row| {
                    row.try_get::<_, DateTime<Utc>>(0)
                        .map_err(|_| RunReadError::Decode {
                            column: "attempt_started_at",
                        })
                })
                .transpose()
            })
            .await
            .map_err(StopFailure::Storage)?;
        let Some(started) = started else {
            return Ok(None);
        };
        observed.attempt_not_before = observed
            .attempt_not_before
            .max(started)
            .max(self.run.created_at.into());
        observed.work_finished = false;
        let Some(action @ (ProviderAction::FailProvider | ProviderAction::FailQuota)) =
            terminal_action(&observed, snapshot)
        else {
            return Ok(None);
        };
        let Some(error) = provider_diagnostic(observed.source, snapshot) else {
            return Ok(None);
        };
        if !still_eligible().await {
            return Ok(None);
        }
        let failure = if action == ProviderAction::FailQuota {
            Failure::ProviderQuota
        } else {
            Failure::TerminalProvider
        };
        match finish_idle_run(
            self.execution,
            self.run,
            Some(failure),
            Some(ProviderEnding {
                startup: Some(attempt),
                error: &error,
                quota: action == ProviderAction::FailQuota,
            }),
            &mut still_eligible,
        )
        .await
        {
            Ok(Ok(ended)) if ended.ended_here => Ok(Some(action)),
            Ok(_) | Err(StopFailure::WatchdogIneligible) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Recover a spawned run via the shared terminalization path. The caller binds
    /// the current pane, transcript and composer to the action and preserves that
    /// eligibility through capture or terminal dispatch.
    pub async fn recover_provider(
        &self,
        state: &mut ProviderRecovery,
        mut observed: ProviderObservation<'_>,
        idle_timeout: Duration,
        spawned: Option<&SpawnedCapacityRetry<'_>>,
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
        observed.attempt_not_before = observed.attempt_not_before.max(self.run.created_at.into());
        let spawned = spawned.filter(|retry| retry.run == self.run.id && retry.session == session);
        let episode = SpawnedCapacityEpisode::from_observation(&observed);
        let applied = state
            .recover_admitted(observed, spawned.is_some(), async |action| {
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
                    ProviderAction::RepromptCapacity => {
                        return match (spawned, episode.as_ref()) {
                            (Some(retry), Some(episode)) => retry.submit(episode).await,
                            (Some(_), None) => Applied::Refused,
                            (None, _) => write(action).await,
                        };
                    }
                    ProviderAction::InterruptReasoning { .. } => return write(action).await,
                    ProviderAction::Complete => None,
                    ProviderAction::FailCapacity => Some(Failure::ProviderCapacity),
                    ProviderAction::FailCapacityDelivery => Some(Failure::UndeliverableReprompt),
                    ProviderAction::FailQuota => Some(Failure::ProviderQuota),
                    ProviderAction::FailProvider => Some(Failure::TerminalProvider),
                    ProviderAction::WaitForInteractiveComposer { .. }
                    | ProviderAction::BlockInteractiveCapacity => return Applied::Refused,
                };
                let quota = observed.source == "codex"
                    && observed
                        .snapshot
                        .and_then(|snapshot| snapshot.current_provider_error())
                        .is_some_and(|error| error.reason() == "usage_limit_exceeded");
                let diagnostic = match action {
                    ProviderAction::FailQuota
                    | ProviderAction::FailProvider
                    | ProviderAction::Complete => observed
                        .snapshot
                        .and_then(|snapshot| provider_diagnostic(observed.source, snapshot)),
                    _ => None,
                };
                let provider = diagnostic.as_deref().map(|error| ProviderEnding {
                    startup: None,
                    error,
                    quota,
                });
                let mut guard = async || still_eligible(action).await;
                match finish_idle_run(self.execution, self.run, failure, provider, &mut guard).await
                {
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

fn provider_diagnostic(source: &str, snapshot: &WatchdogSnapshot) -> Option<String> {
    let provider = match source {
        "claude" => "Claude",
        "codex" => "Codex",
        _ => return None,
    };
    Some(format!(
        "{provider} provider error: {}",
        snapshot.current_provider_error()?.structural_reason()
    ))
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
        pool: &Pool,
        attention: &AttentionStore,
        session: Uuid,
        waiting: bool,
    ) -> Result<bool, DomainError> {
        const REASON: &str = "provider_capacity_composer_wait";
        let session_id = session.to_string();
        let entry_id = format!("session:{session_id}");
        let Some(current) = pool
            .read_snapshot(async |tx| {
                tx.query_opt_as::<AttentionState>(
                    "SELECT * FROM attention_states WHERE entry_id = $1",
                    &[&entry_id],
                )
                .await
            })
            .await
            .map_err(DomainError::internal)?
        else {
            return Ok(false);
        };
        if waiting
            && current.payload["turn_lifecycle"]["generation"].as_i64() != Some(self.generation)
        {
            return Ok(false);
        }
        let fingerprint = format!(
            "capacity-composer:{}:{}:{}",
            self.generation,
            self.error_line,
            self.observed_at.to_rfc3339()
        );
        let matching = current.reason.as_deref() == Some(REASON)
            && current.fingerprint.as_deref() == Some(fingerprint.as_str());
        if waiting {
            if current.state.is_some() && current.reason.as_deref() != Some(REASON) {
                return Ok(false);
            }
            let previous = &current.payload["capacity_episode"];
            if previous["generation"].as_i64() == Some(self.generation)
                && let Ok(time) =
                    serde_json::from_value::<DateTime<Utc>>(previous["observed_at"].clone())
                && (time, previous["line"].as_u64().unwrap_or_default())
                    > (self.observed_at, self.error_line as u64)
            {
                return Ok(false);
            }
        } else if !matching {
            return Ok(false);
        }
        let payload = json!({
            "capacity_episode": {
                "generation": self.generation,
                "observed_at": self.observed_at,
                "line": self.error_line,
            },
        });
        let result = attention
            .transition(AttentionTransition {
                entry_id: &entry_id,
                session_id: Some(&session_id),
                state: waiting.then_some("blocked"),
                reason: waiting.then_some(REASON),
                kind: waiting.then_some("non_actionable"),
                fingerprint: waiting.then_some(fingerprint.as_str()),
                payload: waiting.then_some(&payload),
                expected_attention_id: Some(&current.attention_id),
                expected_fingerprint: current.fingerprint.as_deref(),
                expected_payload: Some(&current.payload),
                ..AttentionTransition::default()
            })
            .await?;
        Ok(result.applied)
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
    guard: &dyn VerifiedWriteGuard,
) -> Applied {
    let mut steps = Vec::with_capacity(4);
    steps.push(sequence_write(Kind::Key, "ctrl_c"));
    if !settle.is_zero() {
        steps.push(SequenceStep::Delay(settle));
    }
    steps.push(sequence_write(Kind::Text, REASONING_CONTINUATION));
    steps.push(sequence_write(Kind::Key, "enter"));
    let report = coordinator
        .run_guarded_sequence(
            SequenceRequest {
                terminal_id: terminal,
                action_key: format!("reasoning-interrupt:{run}"),
                origin: Origin::Automatic,
                lease: None,
                latch: true,
                steps,
                fence: Some(fence),
            },
            guard,
        )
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
