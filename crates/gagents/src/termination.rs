//! Ends an agent run because its owning session ended, as
//! `SessionCoordinator.complete_agent_run` does in `src/gobby/hooks/session_coordinator.py`.
//!
//! Dormant. One transaction under the shared terminal fence settles the run, exits its
//! terminal and expires its sessions; the run's completion is handed off after commit.
//! Nothing may bind it until the run's credentials are revoked after commit and a queued
//! run's eligibility matches Python's.
//! The caller must pass the run id admitted for the hook that ended the session, never one
//! looked up from the session afterwards. The one caller without an admission, the unhealthy
//! sweep, reads the ids and the run's attempt from the run's own row and ends it through
//! [`terminate_ended_session_attempt`], which settles only that attempt.

use std::time::SystemTime;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::mutate::{RunSessionOutcome, StatusSink, transition_run_sessions_in};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_terminals::repository::{State, exit_run_terminal_in, get, get_for_update};
use serde_json::json;
use uuid::Uuid;

use crate::capture::TerminalIncarnation;
use crate::remote_stop::NORMALIZE_METADATA;
use crate::runs::completion::{CompletionDelivery, CompletionHandoff, ComposedResult};
use crate::runs::{RunReadError, RunStatus, TerminalAction};

/// How the session's end settles the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedRunAction<'a> {
    Complete,
    Fail {
        /// An empty reason is stored as `Agent failed`.
        reason: &'a str,
    },
}

/// What the run's sandbox violation log held. The caller reads it before the run is locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxViolations {
    pub count: u32,
    /// The log held more than was counted.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct EndedSessionRun<'a> {
    pub run_id: Uuid,
    pub session_id: Uuid,
    pub action: EndedRunAction<'a>,
    /// `None` or an empty text keeps the stored result.
    pub result: Option<&'a str>,
    pub tool_calls_count: i32,
    pub turns_used: i32,
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state. The caller reads them
    /// before the run is locked.
    pub held_terminals: &'a [Uuid],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedRunOutcome {
    /// This call settled the run and handed off its completion.
    Terminated {
        status: RunStatus,
    },
    /// The run was not pending or running, so only its completion was handed off.
    AlreadyTerminal {
        status: RunStatus,
    },
    /// Another owner recorded a termination decision or a remote stop hold.
    OwnedByTerminator,
    /// The session is not the run's current session, so neither row nor waiter is touched.
    SessionNotBound,
    NotFound,
    /// The run is no longer the attempt its caller read, so neither row nor waiter is touched.
    /// Only [`terminate_ended_session_attempt`] answers it.
    AttemptChanged,
}

/// The run row's own attempt identity, as a caller with no admission read it: a run reset to
/// pending or running under a new attempt has another terminal or start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunAttempt {
    pub terminal_id: Option<Uuid>,
    pub started_at: Option<SystemTime>,
}

/// Settle the run under its row lock, then hand its completion off once after commit.
///
/// Python decides from an unlocked read. Deciding under the lock is stricter: an owner
/// that records its decision before this call gets the lock keeps the run.
///
/// The write holds the terminal fence, as Python's does: a pool with no live fence
/// refuses before anything is written or delivered.
pub async fn terminate_ended_session_run(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    request: &EndedSessionRun<'_>,
) -> Result<EndedRunOutcome, RunReadError> {
    let outcome = pool
        .fenced_transaction(None, async |tx| settle(tx, sessions, request, None).await)
        .await?;
    match outcome {
        EndedRunOutcome::Terminated { status } | EndedRunOutcome::AlreadyTerminal { status } => {
            hand_off(delivery, request.run_id, status).await;
        }
        EndedRunOutcome::OwnedByTerminator
        | EndedRunOutcome::SessionNotBound
        | EndedRunOutcome::NotFound
        | EndedRunOutcome::AttemptChanged => {}
    }
    Ok(outcome)
}

/// As [`terminate_ended_session_run`], for a caller that holds no admission for the hook that
/// ended the session and read `request`'s ids and `attempt` from the run's own row. Under the
/// run's row lock it settles the run only while the run is pending or running at `attempt`; a
/// run at another attempt answers [`EndedRunOutcome::AttemptChanged`], with no write and no
/// hand-off. A run already settled is not handed off either: the owner that settled it owns
/// its delivery.
pub async fn terminate_ended_session_attempt(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    request: &EndedSessionRun<'_>,
    attempt: RunAttempt,
) -> Result<EndedRunOutcome, RunReadError> {
    let outcome = pool
        .fenced_transaction(None, async |tx| {
            settle_ended_session_attempt_in(tx, sessions, request, attempt).await
        })
        .await?;
    if let EndedRunOutcome::Terminated { status } = outcome {
        hand_off(delivery, request.run_id, status).await;
    }
    Ok(outcome)
}

/// Deliver completion for a run whose termination transaction has committed.
pub async fn hand_off(delivery: &dyn CompletionDelivery, run_id: Uuid, status: RunStatus) {
    let status = stored_text(status);
    // The run is already settled, so a refusal while the daemon stops changes nothing here.
    let _ = delivery
        .deliver_completion(CompletionHandoff::Composed {
            run_id,
            result: Some(ComposedResult {
                status: status.to_owned(),
                run_id,
                dirty_paths: None,
                terminal_reason: None,
                incomplete_step: None,
                remediation: None,
                signoff_message: None,
                error: None,
            }),
            message: format!("Agent {run_id} completed with status {status}"),
        })
        .await;
}

/// Settle the admitted attempt inside the caller's fenced transaction.
pub async fn settle_ended_session_attempt_in(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    request: &EndedSessionRun<'_>,
    attempt: RunAttempt,
) -> Result<EndedRunOutcome, RunReadError> {
    settle(tx, sessions, request, Some(attempt)).await
}

/// Settle the run under its row lock. A different pending or running attempt
/// returns [`EndedRunOutcome::AttemptChanged`] before any writes.
async fn settle(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    request: &EndedSessionRun<'_>,
    attempt: Option<RunAttempt>,
) -> Result<EndedRunOutcome, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT status, pending_terminal_action IS NOT NULL, child_session_id,
                    terminal_id, started_at
             FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&request.run_id],
        )
        .await?
    else {
        return Ok(EndedRunOutcome::NotFound);
    };
    // Python's terminal transition locks the run, then its terminal, then its sessions.
    let terminal_id: Option<Uuid> = row.get(3);
    if let Some(terminal_id) = terminal_id {
        get_for_update(tx, terminal_id).await?;
    }
    let session_id = request.session_id;
    let names_run = session_rows(
        tx,
        SessionSelector::SessionIds(&[session_id]),
        RowLock::ForUpdate,
    )
    .await?
    .iter()
    .any(|session| session.agent_run_id == Some(request.run_id));
    // Spawn records the child after launch, so a run may not name its session yet.
    let child: Option<Uuid> = row.get(2);
    if !names_run || child.is_some_and(|child| child != session_id) {
        return Ok(EndedRunOutcome::SessionNotBound);
    }
    let stored = status_from_stored(row.get(0))?;
    if !matches!(stored, RunStatus::Pending | RunStatus::Running) {
        return Ok(EndedRunOutcome::AlreadyTerminal { status: stored });
    }
    let read = RunAttempt {
        terminal_id,
        started_at: row.get(4),
    };
    if attempt.is_some_and(|attempt| attempt != read) {
        return Ok(EndedRunOutcome::AttemptChanged);
    }
    if row.get(1) || crate::remote_stop::run_settlement_held_in(tx, request.run_id).await? {
        return Ok(EndedRunOutcome::OwnedByTerminator);
    }
    let (status, error) = match request.action {
        EndedRunAction::Complete => (RunStatus::Success, None),
        EndedRunAction::Fail { reason } => (
            RunStatus::Error,
            Some(if reason.is_empty() {
                "Agent failed"
            } else {
                reason
            }),
        ),
    };
    let result = request.result.filter(|result| !result.is_empty());
    let ending = RunEnding {
        run_id: request.run_id,
        terminal_id,
        status,
        error,
        result,
        terminal_reason: None,
        counters: Some([request.tool_calls_count, request.turns_used]),
        sandbox_violations: request.sandbox_violations,
        held_terminals: request.held_terminals,
        composed: None,
    };
    store_ending(tx, sessions, &ending).await?;
    Ok(EndedRunOutcome::Terminated { status })
}

/// What a run's last write stores. The caller holds the run's row lock, then its terminal's.
pub(crate) struct RunEnding<'a> {
    pub run_id: Uuid,
    pub terminal_id: Option<Uuid>,
    pub status: RunStatus,
    /// Ignored for a cancelled run, which keeps its stored error.
    pub error: Option<&'a str>,
    /// `None` keeps the stored result.
    pub result: Option<&'a str>,
    pub terminal_reason: Option<&'a str>,
    /// Tool calls, then turns. `None` keeps the stored counts.
    pub counters: Option<[i32; 2]>,
    pub sandbox_violations: Option<SandboxViolations>,
    pub held_terminals: &'a [Uuid],
    /// What the run's waiters get. It is stored for the waiters that read the row.
    pub composed: Option<&'a ComposedResult>,
}

/// Ends the run, its terminal and its sessions, as `_execute_terminal_transition` does in
/// `src/gobby/storage/agents/_lifecycle.py`.
pub(crate) async fn store_ending(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    ending: &RunEnding<'_>,
) -> Result<(), RunReadError> {
    let violations = ending.sandbox_violations;
    let violation_count = violations.map(|violations| i64::from(violations.count));
    let violations_truncated = violations.map(|violations| violations.truncated);
    let tool_calls_count = ending.counters.map(|[tool_calls, _]| tool_calls);
    let turns_used = ending.counters.map(|[_, turns]| turns);
    let completion = ending.composed.map_or_else(
        || json!({}),
        |composed| json!({ "completion": composed.to_value() }),
    );
    // The violation count outlives the log it came from. Without a log, a stored count stays
    // only if it is a whole number, as `sandbox_record` judges it in
    // `src/gobby/storage/agents/_sandbox_records.py`.
    tx.execute(
        "UPDATE agent_runs
         SET status = $2,
             error = CASE WHEN $2 = 'cancelled' THEN error ELSE $3 END,
             result = COALESCE($4, result),
             terminal_reason = $9,
             pending_terminal_action = NULL,
             pending_terminal_reason = NULL,
             termination_requested_at = NULL,
             pid = NULL,
             tool_calls_count = COALESCE($5, tool_calls_count),
             turns_used = COALESCE($6, turns_used),
             resume_metadata_json = CASE
                 WHEN jsonb_typeof(resume_metadata_json -> 'sandbox') = 'object' THEN
                     jsonb_set(
                         resume_metadata_json,
                         '{sandbox}',
                         (resume_metadata_json -> 'sandbox') || CASE
                             WHEN $7::bigint IS NOT NULL THEN jsonb_build_object(
                                 'violation_count', $7::bigint,
                                 'violation_count_truncated', $8::boolean
                             )
                             WHEN jsonb_typeof(
                                     resume_metadata_json #> '{sandbox,violation_count}'
                                 ) = 'number'
                                 AND resume_metadata_json #>> '{sandbox,violation_count}'
                                     ~ '^[0-9]+$'
                             THEN jsonb_build_object(
                                 'violation_count',
                                 resume_metadata_json #> '{sandbox,violation_count}',
                                 'violation_count_truncated',
                                 COALESCE(
                                     resume_metadata_json
                                         #> '{sandbox,violation_count_truncated}'
                                         = 'true'::jsonb,
                                     false
                                 )
                             )
                             ELSE jsonb_build_object(
                                 'violation_count', 0,
                                 'violation_count_truncated', false
                             )
                         END
                     ) || $10::jsonb
                 WHEN $10::jsonb = '{}'::jsonb THEN resume_metadata_json
                 -- Metadata Python cannot read as an object reads as empty there
                 -- (`normalize_resume_metadata`), so the result replaces it. Text jsonb
                 -- cannot hold, such as an escaped NUL, also reads as empty here.
                 WHEN jsonb_typeof(resume_metadata_json) = 'string'
                     AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                 THEN CASE
                     WHEN jsonb_typeof((resume_metadata_json #>> '{}')::jsonb) = 'object'
                     THEN (resume_metadata_json #>> '{}')::jsonb || $10::jsonb
                     ELSE $10::jsonb
                 END
                 WHEN jsonb_typeof(resume_metadata_json) = 'object'
                 THEN resume_metadata_json || $10::jsonb
                 ELSE $10::jsonb
             END,
             completed_at = statement_timestamp(),
             updated_at = statement_timestamp()
         WHERE id = $1",
        &[
            &ending.run_id,
            &stored_text(ending.status),
            &ending.error,
            &ending.result,
            &tool_calls_count,
            &turns_used,
            &violation_count,
            &violations_truncated,
            &ending.terminal_reason,
            &completion,
        ],
    )
    .await?;
    if let Some(terminal_id) = ending.terminal_id {
        exit_run_terminal_in(tx, terminal_id, ending.held_terminals).await?;
    }
    // A daemon stop parks the sessions, so they resume when the daemon returns.
    let outcome = if ending.terminal_reason == Some("daemon_stop") {
        RunSessionOutcome::Idle
    } else {
        RunSessionOutcome::Expired
    };
    transition_run_sessions_in(tx, ending.run_id, outcome, sessions).await?;
    Ok(())
}

/// End a pending or running run as failed with `error` in the caller's transaction,
/// stopping nothing and changing no terminal; its sessions expire. Its stored result and
/// counts are kept. Returns `false`, changing nothing, when the run is missing or no longer
/// pending or running.
pub async fn fail_run_in(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    run_id: Uuid,
    error: &str,
) -> Result<bool, RunReadError> {
    if tx
        .query_opt(
            "SELECT 1 FROM agent_runs
             WHERE id = $1 AND status IN ('pending', 'running') FOR UPDATE",
            &[&run_id],
        )
        .await?
        .is_none()
    {
        return Ok(false);
    }
    let ending = RunEnding {
        run_id,
        terminal_id: None,
        status: RunStatus::Error,
        error: Some(error),
        result: None,
        terminal_reason: None,
        counters: None,
        sandbox_violations: None,
        held_terminals: &[],
        composed: None,
    };
    store_ending(tx, sessions, &ending).await?;
    Ok(true)
}

/// What a terminator records before it captures or stops anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminationIntent<'a> {
    pub run_id: Uuid,
    pub action: TerminalAction,
    pub reason: Option<&'a str>,
    /// Becomes the result only when the stored result is empty.
    pub result_prefix: Option<&'a str>,
}

pub(crate) fn idle_termination_lock(run: Uuid) -> String {
    format!("watchdog-termination:{run}")
}

/// What the capture write must find unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureState {
    pub result: Option<String>,
    pub capture_id: Option<String>,
    pub capture_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentOutcome {
    Recorded(CaptureState),
    /// The run is not pending or running, so nothing changed.
    NotActive {
        status: RunStatus,
    },
    NotFound,
}

/// Record a retryable terminal intent, as `record_termination_intent` does in
/// `src/gobby/storage/agents/_termination.py`. Action and reason are overwritten, as there.
///
/// Python keeps the first request time; here each intent stamps a request time strictly
/// later than the one it replaces, read under the row lock, even when the clock ties or runs
/// behind it. So an overwritten intent never carries its predecessor's time, and a writer
/// that compares action, reason and time clears only its own. The time orders retries, so
/// a run whose intent is rewritten moves back in that order.
///
/// Python updates, then reads the run again. Judging under the row lock instead makes the
/// reported status the one that was judged.
pub async fn record_termination_intent(
    pool: &Pool,
    intent: &TerminationIntent<'_>,
) -> Result<IntentOutcome, RunReadError> {
    pool.fenced_transaction(None, async |tx| store_intent(tx, intent).await)
        .await
}

pub(crate) async fn store_intent(
    tx: &Transaction<'_>,
    intent: &TerminationIntent<'_>,
) -> Result<IntentOutcome, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT status FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&intent.run_id],
        )
        .await?
    else {
        return Ok(IntentOutcome::NotFound);
    };
    let status = status_from_stored(row.get(0))?;
    if !matches!(status, RunStatus::Pending | RunStatus::Running) {
        return Ok(IntentOutcome::NotActive { status });
    }
    let action = stored_action(intent.action);
    let prefix = intent.result_prefix.filter(|prefix| !prefix.is_empty());
    let row = tx
        .query_one(
            "UPDATE agent_runs
             SET pending_terminal_action = $2,
                 pending_terminal_reason = $3,
                 termination_requested_at = GREATEST(
                     statement_timestamp(),
                     termination_requested_at + interval '1 microsecond'
                 ),
                 result = COALESCE(NULLIF(result, ''), $4, result),
                 updated_at = statement_timestamp()
             WHERE id = $1
             RETURNING result, capture_id, capture_revision",
            &[&intent.run_id, &action, &intent.reason, &prefix],
        )
        .await?;
    Ok(IntentOutcome::Recorded(CaptureState {
        result: row.get(0),
        capture_id: row.get(1),
        capture_revision: row.get(2),
    }))
}

const fn stored_action(action: TerminalAction) -> &'static str {
    match action {
        TerminalAction::Complete => "complete",
        TerminalAction::Fail => "fail",
        TerminalAction::Timeout => "timeout",
        TerminalAction::Cancel => "cancel",
    }
}

/// The attempt that `run` and its terminal are on now, with the request time of the stored
/// intent, which tells that intent from a later one.
const INTENT_ATTEMPT: &str = "jsonb_build_object(
    'requested_at', EXTRACT(EPOCH FROM run.termination_requested_at),
    'started_at', EXTRACT(EPOCH FROM run.started_at),
    'terminal_id', run.terminal_id,
    'attempt_generation',
        (SELECT attempt_generation FROM terminals WHERE id = run.terminal_id))";

/// Names the run's current attempt beside its stored intent, and returns the intent's request
/// time. Whoever finds the intent later asks [`withdraw_replaced_intent`] first, then names
/// the attempt again, which keeps what the intent could not name before. Old metadata that is
/// no object, also once read out of its text, is replaced, as Python's writers replace it. The
/// caller holds the run's and the terminal's locks.
pub(crate) async fn bind_intent(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<Option<SystemTime>, RunReadError> {
    let row = tx
        .query_one(
            &format!(
                "UPDATE agent_runs AS run
                 SET resume_metadata_json =
                     CASE WHEN jsonb_typeof({NORMALIZE_METADATA}) = 'object'
                          THEN {NORMALIZE_METADATA} ELSE '{{}}'::jsonb END
                     || jsonb_build_object('terminal_intent_attempt', {INTENT_ATTEMPT})
                 WHERE run.id = $1
                 RETURNING run.termination_requested_at"
            ),
            &[&run_id],
        )
        .await?;
    Ok(row.get(0))
}

/// Clears the run's stored intent when [`bind_intent`] named another attempt for it than the
/// one the run is on now, and returns whether it did. An intent that names no attempt stays,
/// and a start or terminal the run did not have yet when it was named matches any: gaining one
/// does not replace the attempt. The caller holds the run's and the terminal's locks.
pub(crate) async fn withdraw_replaced_intent(
    tx: &Transaction<'_>,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    let withdrawn = tx
        .execute(
            &format!(
                "UPDATE agent_runs AS run
                 SET pending_terminal_action = NULL,
                     pending_terminal_reason = NULL,
                     termination_requested_at = NULL,
                     updated_at = statement_timestamp()
                 WHERE run.id = $1
                   AND run.status IN ('pending', 'running')
                   AND run.resume_metadata_json -> 'terminal_intent_attempt' -> 'requested_at'
                       = to_jsonb(EXTRACT(EPOCH FROM run.termination_requested_at))
                   AND NOT {INTENT_ATTEMPT} @> jsonb_strip_nulls(
                       run.resume_metadata_json -> 'terminal_intent_attempt')"
            ),
            &[&run_id],
        )
        .await?;
    Ok(withdrawn == 1)
}

/// Terminal text to keep with a run, and what its snapshot had to drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCapture<'a> {
    pub text: &'a str,
    pub truncated: bool,
    /// `None` when the snapshot could not count them.
    pub dropped_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

/// Store `capture` in the run's result, as `replace_capture_slot` does in
/// `src/gobby/storage/agents/_termination.py`. `None` means nothing was written: the run is
/// not active, or its capture is no longer the `expected` one.
pub async fn store_capture(
    pool: &Pool,
    run_id: Uuid,
    expected: &CaptureState,
    capture: &TerminalCapture<'_>,
) -> Result<Option<CaptureState>, RunReadError> {
    store_capture_as(pool, run_id, expected, capture, None).await
}

/// The run instance a terminator admitted. A write made for it lands only while the run
/// keeps this terminal and start time, and this child session and request time when they
/// are bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Admitted {
    pub terminal_id: Option<Uuid>,
    pub started_at: Option<SystemTime>,
    /// `None` leaves the child unbound; `Some(None)` requires the run to have none.
    pub child_session: Option<Option<Uuid>>,
    /// `None` leaves the request time unbound; `Some(None)` requires the run to have none.
    pub requested_at: Option<Option<SystemTime>>,
    pub terminal_attempt: Option<i32>,
}

impl Admitted {
    /// The bind flags and values the guarded writes compare, in order: child bound, child,
    /// request time bound, request time.
    fn bindings(&self) -> (bool, Option<Uuid>, bool, Option<SystemTime>) {
        (
            self.child_session.is_some(),
            self.child_session.flatten(),
            self.requested_at.is_some(),
            self.requested_at.flatten(),
        )
    }
}

/// Whether the run is gone or is no longer the instance `admitted` names.
pub(crate) async fn superseded(
    pool: &Pool,
    run_id: Uuid,
    admitted: &Admitted,
) -> Result<bool, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        superseded_in(tx, run_id, admitted, false).await
    })
    .await
}

/// Clears the fail `intent` its driver stored at `requested_at`, and returns whether it did.
/// With `superseded_only` it clears only once the run is another instance than `admitted`;
/// without it, as when the host holds another attempt of the terminal, the unchanged run's
/// intent clears too. The action, reason and request time must still match the recorded intent.
pub(crate) async fn release_intent(
    pool: &Pool,
    intent: &TerminationIntent<'_>,
    admitted: &Admitted,
    requested_at: Option<SystemTime>,
    superseded_only: bool,
) -> Result<bool, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        if superseded_only && !superseded_in(tx, intent.run_id, admitted, true).await? {
            return Ok(false);
        }
        let released = tx
            .execute(
                "UPDATE agent_runs
                 SET pending_terminal_action = NULL,
                     pending_terminal_reason = NULL,
                     termination_requested_at = NULL,
                     updated_at = statement_timestamp()
                 WHERE id = $1
                   AND status IN ('pending', 'running')
                   AND pending_terminal_action = $2
                   AND pending_terminal_reason IS NOT DISTINCT FROM $3
                   AND termination_requested_at = $4",
                &[
                    &intent.run_id,
                    &stored_action(intent.action),
                    &intent.reason,
                    &requested_at,
                ],
            )
            .await?;
        Ok::<_, RunReadError>(released == 1)
    })
    .await
}

/// [`superseded`] inside `tx`. With `lock`, the run row stays held until `tx` ends.
pub(crate) async fn superseded_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    admitted: &Admitted,
    lock: bool,
) -> Result<bool, RunReadError> {
    let (child_bound, child, requested_bound, requested) = admitted.bindings();
    let statement = format!(
        "SELECT terminal_id IS DISTINCT FROM $2::uuid
                OR started_at IS DISTINCT FROM $3::timestamptz
                OR ($4::bool AND child_session_id IS DISTINCT FROM $5::uuid)
                OR ($6::bool AND termination_requested_at IS DISTINCT FROM $7::timestamptz)
         FROM agent_runs WHERE id = $1{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let row = tx
        .query_opt(
            statement.as_str(),
            &[
                &run_id,
                &admitted.terminal_id,
                &admitted.started_at,
                &child_bound,
                &child,
                &requested_bound,
                &requested,
            ],
        )
        .await?;
    if row.is_none_or(|row| row.get(0)) {
        return Ok(true);
    }
    let Some(attempt) = admitted.terminal_attempt else {
        return Ok(false);
    };
    let Some(terminal_id) = admitted.terminal_id else {
        return Ok(true);
    };
    let terminal = if lock {
        get_for_update(tx, terminal_id).await?
    } else {
        get(tx, terminal_id).await?
    };
    Ok(terminal.is_none_or(|terminal| terminal.attempt_generation != attempt))
}

/// [`store_capture`], which with `admitted` also stores nothing once the run is another
/// instance.
pub(crate) async fn store_capture_as(
    pool: &Pool,
    run_id: Uuid,
    expected: &CaptureState,
    capture: &TerminalCapture<'_>,
    admitted: Option<&Admitted>,
) -> Result<Option<CaptureState>, RunReadError> {
    let bound = admitted.is_some();
    let started_at = admitted.and_then(|admitted| admitted.started_at);
    let terminal_id = admitted.and_then(|admitted| admitted.terminal_id);
    let (child_bound, child_session, requested_bound, requested_at) =
        admitted.map_or((false, None, false, None), Admitted::bindings);
    let capture_id = expected
        .capture_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    // A slot written before the delimiter was renamed keeps its own.
    let older = format!("GOBBY TMUX CAPTURE {capture_id} ---");
    let keeps_older = expected.capture_id.is_some()
        && expected
            .result
            .as_deref()
            .is_some_and(|result| result.contains(&format!("--- {older}")));
    let label = if keeps_older {
        older
    } else {
        format!("GOBBY TERMINAL CAPTURE {capture_id} ---")
    };
    let marker = format!("--- {label}");
    let count = |bytes: Option<u64>| bytes.map_or_else(|| "null".to_owned(), |n| n.to_string());
    let slot = format!(
        "{marker}\n{{\"truncated\":{},\"dropped_bytes\":{},\"total_bytes\":{}}}\n{}\n--- END {label}",
        capture.truncated,
        count(capture.dropped_bytes),
        count(capture.total_bytes),
        capture.text,
    );
    pool.fenced_transaction(None, async |tx| {
        if let Some(admitted) = admitted
            && admitted.terminal_attempt.is_some()
            && superseded_in(tx, run_id, admitted, true).await?
        {
            return Ok(None);
        }
        let row = tx
            .query_opt(
                "UPDATE agent_runs
                 SET result = CASE
                         WHEN capture_id IS NULL THEN
                             CASE
                                 WHEN COALESCE(result, '') = '' THEN $2::text
                                 ELSE result || E'\\n\\n' || $2::text
                             END
                         ELSE LEFT(result, STRPOS(result, $3::text) - 1) || $2::text
                     END,
                     capture_id = $4::text,
                     capture_revision = capture_revision + 1,
                     updated_at = statement_timestamp()
                 WHERE id = $1
                   AND status IN ('pending', 'running')
                   AND (
                       (capture_id IS NULL AND capture_revision = 0 AND $5::bigint = 0)
                       OR (capture_id = $4::text AND capture_revision = $5::bigint)
                   )
                   AND (capture_id IS NULL OR STRPOS(COALESCE(result, ''), $3::text) > 0)
                   AND (NOT $9::bool
                        OR (terminal_id IS NOT DISTINCT FROM $8::uuid
                            AND started_at IS NOT DISTINCT FROM $6::timestamptz
                            AND (NOT $10::bool
                                 OR child_session_id IS NOT DISTINCT FROM $7::uuid)
                            AND (NOT $11::bool
                                 OR termination_requested_at
                                    IS NOT DISTINCT FROM $12::timestamptz)))
                 RETURNING result, capture_id, capture_revision",
                &[
                    &run_id,
                    &slot,
                    &marker,
                    &capture_id,
                    &expected.capture_revision,
                    &started_at,
                    &child_session,
                    &terminal_id,
                    &bound,
                    &child_bound,
                    &requested_bound,
                    &requested_at,
                ],
            )
            .await?;
        Ok(row.map(|row| CaptureState {
            result: row.get(0),
            capture_id: row.get(1),
            capture_revision: row.get(2),
        }))
    })
    .await
}

pub(crate) const fn stored_text(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Pending => "pending",
        RunStatus::Running => "running",
        RunStatus::Success => "success",
        RunStatus::Error => "error",
        RunStatus::Timeout => "timeout",
        RunStatus::Cancelled => "cancelled",
    }
}

pub(crate) fn status_from_stored(text: &str) -> Result<RunStatus, RunReadError> {
    [
        RunStatus::Queued,
        RunStatus::Pending,
        RunStatus::Running,
        RunStatus::Success,
        RunStatus::Error,
        RunStatus::Timeout,
        RunStatus::Cancelled,
    ]
    .into_iter()
    .find(|status| stored_text(*status) == text)
    .ok_or(RunReadError::Decode { column: "status" })
}

/// A prompt failure reported by the run's authenticated node.
pub struct RemotePromptFailure<'a> {
    pub machine_id: Uuid,
    pub run_id: Uuid,
    /// The caller redacts the node's diagnostics before constructing the reason.
    pub reason: &'a str,
    pub held_terminals: &'a [Uuid],
}

pub enum RemotePromptFailureOutcome {
    NotFound,
    Ineligible,
    /// The caller may stop this exact incarnation after the transaction commits.
    Settled {
        terminal: Option<TerminalIncarnation>,
    },
}

/// Fail a run only while its child still carries the provisional provider identity.
pub async fn settle_remote_prompt_delivery_failure(
    pool: &Pool,
    sessions: StatusSink,
    failure: &RemotePromptFailure<'_>,
) -> Result<RemotePromptFailureOutcome, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        settle_prompt_failure_in(tx, sessions, failure, true).await
    })
    .await
}

/// The same for a run on the caller's own machine. The caller stops the terminal and records
/// that stop in this transaction.
pub async fn settle_local_prompt_delivery_failure_in(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    failure: &RemotePromptFailure<'_>,
) -> Result<RemotePromptFailureOutcome, RunReadError> {
    settle_prompt_failure_in(tx, sessions, failure, false).await
}

/// `remote` also records the stop that the run's node owes.
async fn settle_prompt_failure_in(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    failure: &RemotePromptFailure<'_>,
    remote: bool,
) -> Result<RemotePromptFailureOutcome, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT status, terminal_id, child_session_id, id, machine_id FROM agent_runs
                 WHERE id = $1 AND machine_id = $2 FOR UPDATE",
            &[&failure.run_id, &failure.machine_id],
        )
        .await?
    else {
        return Ok(RemotePromptFailureOutcome::NotFound);
    };
    let status = status_from_stored(row.get(0))?;
    let Some(child_id) = row.get::<_, Option<Uuid>>(2) else {
        return Ok(RemotePromptFailureOutcome::Ineligible);
    };
    if !matches!(status, RunStatus::Pending | RunStatus::Running) {
        return Ok(RemotePromptFailureOutcome::Ineligible);
    }

    // Keep the termination owner's run, terminal, session lock order. Hold the
    // child row so a concurrent provider bind cannot overtake the failure.
    let terminal_id: Option<Uuid> = row.get(1);
    let terminal = match terminal_id {
        Some(id) => get_for_update(tx, id).await?,
        None => None,
    };
    if tx
        .query_opt(
            "SELECT id FROM sessions WHERE id = $1 AND external_id = id::text FOR UPDATE",
            &[&child_id],
        )
        .await?
        .is_none()
    {
        return Ok(RemotePromptFailureOutcome::Ineligible);
    }
    let terminal = terminal.as_ref().filter(|terminal| {
        terminal.machine_id == failure.machine_id
            && terminal.agent_run_id == Some(failure.run_id)
            && matches!(terminal.state, State::Pending | State::Live)
    });
    if terminal_id.is_some() && terminal.is_none() {
        return Ok(RemotePromptFailureOutcome::Ineligible);
    }
    if remote {
        if let Some(terminal) = terminal {
            crate::remote_stop::hold_prompt_failure_in(tx, failure.run_id, terminal).await?;
        }
        crate::remote_stop::record_prompt_failure_in(tx, row.get(3), row.get(4)).await?;
    }
    let ending = RunEnding {
        run_id: failure.run_id,
        terminal_id,
        status: RunStatus::Error,
        error: Some(failure.reason),
        result: None,
        terminal_reason: None,
        counters: None,
        sandbox_violations: None,
        held_terminals: failure.held_terminals,
        composed: None,
    };
    store_ending(tx, sessions, &ending).await?;
    let terminal = terminal.map(TerminalIncarnation::from);
    Ok(RemotePromptFailureOutcome::Settled { terminal })
}
