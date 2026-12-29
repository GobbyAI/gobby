//! Dormant completed-turn recovery for the transcript watchdog.

use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::host::ComposerActivity;
use crate::runs::RunStatus;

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
    pub idle_timeout: Duration,
    pub max_reprompt_attempts: usize,
}

#[derive(Default)]
pub struct CompletedTurnRecovery;

impl CompletedTurnRecovery {
    pub async fn recover<F, Fut>(&mut self, _observed: Observation<'_>, _apply: F) -> Option<Action>
    where
        F: FnMut(Action) -> Fut,
        Fut: Future<Output = Applied>,
    {
        None
    }
}
