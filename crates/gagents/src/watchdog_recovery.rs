//! Dormant completed-turn recovery for the transcript watchdog.

use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_tasks::query::projected_state;
use uuid::Uuid;

use crate::host::{ComposerActivity, ComposerState};
use crate::idle_activity::session_activity;
use crate::runs::{AgentRunRow, RunStatus};
use crate::session_port::{AgentRunLookup, recover_agent_run};
use crate::termination_execution::{Execution, finish_idle_run};

pub mod provider;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Reprompt,
    Complete,
    Fail(Failure),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    GobbyMcpStartup,
    UnansweredReprompt,
    Exhausted,
    UndeliverableReprompt,
    ProviderCapacity,
    ProviderQuota,
    TerminalProvider,
}

impl Failure {
    /// A fixed diagnostic safe to store without including provider or pane text.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::ProviderCapacity => "provider capacity after max reprompt attempts",
            Self::ProviderQuota => "provider_quota_exhausted",
            Self::TerminalProvider => "provider_error",
            Self::GobbyMcpStartup => {
                "Gobby MCP proxy startup failed and no successful call was observed"
            }
            Self::UnansweredReprompt => {
                "no new turn after completed-turn reprompt within the idle timeout"
            }
            Self::Exhausted => {
                "completed turns without workflow progress after max reprompt attempts"
            }
            Self::UndeliverableReprompt => {
                "idle reprompt could not be delivered after max attempts"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Applied {
    Acknowledged,
    Refused,
    Undelivered,
}

pub struct Observation<'a> {
    pub status: RunStatus,
    pub parked: bool,
    pub focused: bool,
    pub live_turn: bool,
    pub composer: Option<&'a ComposerActivity>,
    pub remote: bool,
    pub interactive_without_idle_ttl: bool,
    pub transcript: &'a str,
    pub completion_line: usize,
    pub completed_at: DateTime<Utc>,
    pub workflow_fingerprint: Option<&'a str>,
    pub work_finished: bool,
    pub task_or_workflow_bound: bool,
    pub requires_gobby_mcp: bool,
    pub gobby_startup_failed: bool,
    pub successful_mcp_call: Option<bool>,
    pub now: DateTime<Utc>,
    /// Monotonic time spent awake since the host clock's origin.
    pub awake_elapsed: Duration,
    /// Effective `terminals.idle_timeout_seconds` for this run.
    pub idle_timeout: Duration,
    /// `terminals.max_reprompt_attempts` from the same configuration snapshot.
    pub max_reprompt_attempts: usize,
}

struct Completion {
    transcript: String,
    line: usize,
    at: DateTime<Utc>,
}

impl Completion {
    fn matches(&self, observed: &Observation<'_>) -> bool {
        self.transcript == observed.transcript
            && self.line == observed.completion_line
            && self.at == observed.completed_at
    }
}

struct DeliveredReprompt {
    completion: Completion,
    at_awake_time: Duration,
}

/// Recovery accounting for one run. The owner keeps this only while the run is active.
#[derive(Default)]
pub struct CompletedTurnRecovery {
    workflow_fingerprint: Option<String>,
    last_reprompt: Option<DeliveredReprompt>,
    successful_reprompts: usize,
    undelivered_reprompts: usize,
    settled: bool,
}

impl CompletedTurnRecovery {
    /// Apply one eligible recovery action through the owner of the effect. The
    /// effect owner must recheck current run and terminal authority at delivery.
    pub async fn recover(
        &mut self,
        observed: Observation<'_>,
        mut apply: impl AsyncFnMut(Action) -> Applied,
    ) -> Option<Action> {
        if observed.interactive_without_idle_ttl {
            *self = Self::default();
            return None;
        }
        let action = self.action(&observed)?;
        if action != Action::Reprompt {
            return self.settle(action, &mut apply).await;
        }

        match apply(action).await {
            Applied::Acknowledged => {
                self.undelivered_reprompts = 0;
                self.successful_reprompts = self.successful_reprompts.saturating_add(1);
                self.last_reprompt = Some(DeliveredReprompt {
                    completion: Completion {
                        transcript: observed.transcript.to_owned(),
                        line: observed.completion_line,
                        at: observed.completed_at,
                    },
                    at_awake_time: observed.awake_elapsed,
                });
                Some(action)
            }
            Applied::Refused => None,
            Applied::Undelivered => {
                self.undelivered_reprompts = self.undelivered_reprompts.saturating_add(1);
                if self.undelivered_reprompts < observed.max_reprompt_attempts {
                    return None;
                }
                self.settle(Action::Fail(Failure::UndeliverableReprompt), &mut apply)
                    .await
            }
        }
    }

    fn action(&mut self, observed: &Observation<'_>) -> Option<Action> {
        if self.settled || !observed.allows_recovery() {
            return None;
        }
        if observed.work_finished {
            return Some(Action::Complete);
        }
        let lookup_succeeded = observed.workflow_fingerprint.is_some();
        if lookup_succeeded
            && (observed.requires_gobby_mcp || !observed.task_or_workflow_bound)
            && observed.gobby_startup_failed
            && observed.successful_mcp_call == Some(false)
        {
            return Some(Action::Fail(Failure::GobbyMcpStartup));
        }
        if let Some(previous) = &self.last_reprompt
            && previous.completion.matches(observed)
        {
            return (observed
                .awake_elapsed
                .saturating_sub(previous.at_awake_time)
                >= observed.idle_timeout)
                .then_some(Action::Fail(Failure::UnansweredReprompt));
        }

        if let Some(current) = observed.workflow_fingerprint {
            let previous = self.workflow_fingerprint.as_deref();
            if previous != Some(current) {
                if previous.is_some() {
                    self.successful_reprompts = 0;
                }
                self.workflow_fingerprint = Some(current.to_owned());
            }
        }
        if self.successful_reprompts >= observed.max_reprompt_attempts {
            return Some(if lookup_succeeded && !observed.task_or_workflow_bound {
                Action::Complete
            } else {
                Action::Fail(Failure::Exhausted)
            });
        }
        if self.undelivered_reprompts >= observed.max_reprompt_attempts {
            return Some(Action::Fail(Failure::UndeliverableReprompt));
        }
        Some(Action::Reprompt)
    }

    async fn settle(
        &mut self,
        action: Action,
        apply: &mut impl AsyncFnMut(Action) -> Applied,
    ) -> Option<Action> {
        self.settled = apply(action).await == Applied::Acknowledged;
        self.settled.then_some(action)
    }
}

/// Dormant native effect boundary for one observed run. Reprompt delivery uses
/// the daemon's guarded terminal writer when the idle-check caller is bound.
pub struct NativeRecovery<'a> {
    pub execution: Execution<'a>,
    pub pulse: &'a ActivityPulse,
    pub run: &'a AgentRunRow,
}

impl NativeRecovery<'_> {
    /// Recheck session binding and recency using the native readers before the
    /// owner is allowed to act. `still_eligible` checks the live turn, focus and
    /// composer. The writer must also enforce these checks at submission.
    pub async fn recover(
        &self,
        state: &mut CompletedTurnRecovery,
        mut observation: Observation<'_>,
        mut still_eligible: impl AsyncFnMut() -> bool,
        mut reprompt: impl AsyncFnMut() -> Applied,
    ) -> Option<Action> {
        let session = self.run.child_session_id?;
        let pool = self.execution.pool;
        let machine = self.execution.machine_id;
        if self.run.machine_id != machine {
            return None;
        }
        observation.status = self.run.status;
        let timeout = observation.idle_timeout;
        let applied = state
            .recover(observation, async |action| {
                let lookup = recover_agent_run(pool, machine, session, Some(self.run.id)).await;
                if !matches!(lookup, AgentRunLookup::Found(run) if run.id == self.run.id)
                    || !session_activity(pool, self.pulse, machine, session, timeout, Utc::now())
                        .await
                        .is_ok_and(|activity| activity.stale && !activity.recent)
                    || !still_eligible().await
                {
                    return Applied::Refused;
                }
                let failure = match action {
                    Action::Reprompt => return reprompt().await,
                    Action::Complete => None,
                    Action::Fail(failure) => Some(failure),
                };
                match finish_idle_run(self.execution, self.run, failure, None, &mut still_eligible)
                    .await
                {
                    Ok(Ok(ended)) if ended.ended_here => Applied::Acknowledged,
                    _ => Applied::Refused,
                }
            })
            .await;
        if let Some(action) = applied {
            tracing::info!(target: "gobby", run_id = %self.run.id, %session, ?action, "watchdog recovery applied");
        }
        if applied == Some(Action::Reprompt)
            && let Some(task) = self.run.task_id
        {
            record_reprompt(pool, task, self.run.id, session, Retry::CompletedTurn).await;
        }
        applied
    }
}

enum Retry {
    CompletedTurn,
    Capacity,
    Reasoning,
}

async fn record_reprompt(pool: &Pool, task: Uuid, run: Uuid, session: Uuid, retry: Retry) {
    let state = projected_state();
    let statement = format!(
        "INSERT INTO task_lifecycle_events (task_id, from_state, to_state, reason, by_actor)
         SELECT t.id, {state}, {state}, $3, 'agent_idle_watchdog'
         FROM tasks t JOIN agent_runs r ON r.task_id = t.id
         WHERE t.id = $1 AND r.id = $2 AND r.child_session_id = $4"
    );
    let (action, detail) = match retry {
        Retry::CompletedTurn => ("completed_turn_reprompt", " latest_turn_kind=completed"),
        Retry::Capacity => ("capacity_reprompt", ""),
        Retry::Reasoning => ("reasoning_interrupt", " latest_activity_kind=reasoning"),
    };
    let reason = format!("agent_idle_watchdog:{action} run_id={run} session_id={session}{detail}");
    if pool
        .fenced_transaction(None, async |tx| {
            tx.execute(&statement, &[&task, &run, &reason, &session])
                .await?;
            Ok::<(), TransactionError>(())
        })
        .await
        .is_err()
    {
        tracing::warn!(target: "gobby", task_id = %task, run_id = %run, "watchdog task event was not recorded");
    }
}

impl Observation<'_> {
    fn allows_recovery(&self) -> bool {
        self.status == RunStatus::Running
            && !self.parked
            && !self.focused
            && !self.live_turn
            && (self.now - self.completed_at)
                .to_std()
                .is_ok_and(|age| age >= self.idle_timeout)
            && self
                .composer
                .is_none_or(|composer| allows_composer(composer, self.remote))
    }
}

pub fn allows_composer(composer: &ComposerActivity, remote: bool) -> bool {
    composer.blocked_reason.is_none()
        && composer.open_turn_fingerprint.is_none()
        && match composer.state {
            ComposerState::Empty => true,
            ComposerState::Held { .. } => !remote,
            ComposerState::Draft | ComposerState::Unknown => false,
        }
}
