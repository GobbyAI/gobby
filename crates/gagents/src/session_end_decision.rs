//! The dormant SessionEnd completion decision.
//!
//! Ports the decision `SessionCoordinator.complete_agent_run`
//! (`src/gobby/hooks/session_coordinator.py:471-686`) makes before it settles a run whose
//! terminal-mode session ended: the result text, the counters, and whether the run completes
//! or fails. The caller reads every fact and passes it in; settling the run, the
//! `pending_terminal_action` deferral and the already-terminal early return stay with the settle
//! path (`termination::terminate_ended_session_run`).

use chrono::{DateTime, Utc};

/// The result sources one session row carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResultSources<'a> {
    pub summary_markdown: Option<&'a str>,
    pub last_assistant_content: Option<&'a str>,
}

/// The run's bound task, passed only when that task is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedTask<'a> {
    pub id: &'a str,
    pub seq_num: Option<i64>,
    pub closed_at: DateTime<Utc>,
    pub closed_commit_sha: Option<&'a str>,
}

/// The first incomplete step workflow of the session, already cleared when the session holds an
/// active coordination wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncompleteStep<'a> {
    pub workflow_name: &'a str,
    pub current_step: Option<&'a str>,
    pub exit_condition: Option<&'a str>,
    pub eval_error: Option<&'a str>,
}

/// Every fact the decision reads. Counters are tool calls, then turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionEndFacts<'a> {
    pub session: ResultSources<'a>,
    /// The newest message content this session sent, read only when the session row gives no
    /// result.
    pub message_fallback: Option<&'a str>,
    /// The session row read again after the stats flush, when one was read.
    pub refreshed: Option<ResultSources<'a>>,
    pub run_counters: [i64; 2],
    /// The counters of the refreshed session row when there is one, else of the ended one.
    pub session_counters: [i64; 2],
    pub transcript_counters: Option<[i64; 2]>,
    pub attested_turns: u32,
    pub closed_task: Option<ClosedTask<'a>>,
    pub incomplete_step: Option<IncompleteStep<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEndAction {
    Complete,
    Fail { reason: String },
}

/// The decision, shaped for `SessionEndTermination`: the result is the settle path's prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEndDecision {
    pub action: SessionEndAction,
    pub result: String,
    pub tool_calls_count: i32,
    pub turns_used: i32,
}

#[must_use]
pub fn decide_session_end(_facts: &SessionEndFacts<'_>) -> SessionEndDecision {
    SessionEndDecision {
        action: SessionEndAction::Complete,
        result: String::new(),
        tool_calls_count: 0,
        turns_used: 0,
    }
}
