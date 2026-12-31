//! `end_agent_run`: an agent ends its own run, ported from
//! `src/gobby/mcp_proxy/tools/agents_lifecycle_tools.py` and `_complete_self_terminated_run`
//! in `src/gobby/mcp_proxy/tools/agents_termination.py`, for a run with a managed terminal on
//! this machine. Dormant: no production caller yet.
//!
//! The daemon caller owns what Python does around this: it gathers the exit facts and counters,
//! cleans up after the run and registers the tool.
//!
//! The run is checked against the row it was looked up as under its row lock, and the
//! handoff is staged only there. Every host call is bound to the terminal incarnation read
//! under that lock, and the ending stores only while the run is still the one admitted.
//!
//! One difference from Python: Python answers `kill_failed` "agent run has no terminal" when
//! the run's terminal row is gone. The terminal foreign key keeps a run from naming a missing
//! row, so a missing row under the lock answers as a storage failure.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::agent_end_stage::{
    AgentEndPayload, build_agent_end_payload, stage_agent_end_handoff,
};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{State, get_for_update};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio::task::{JoinError, JoinSet};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::capture::{
    EndBinding, RunTerminal, RunTermination, StopEffect, StopFailure, StoppedTerminal,
    TerminalIncarnation, end_bound_run, stop_recorded,
};
use crate::runs::completion::{CompletionDelivery, ComposedResult, ExitFacts, compose_exit};
use crate::runs::store::HubRuns;
use crate::runs::{AgentRunRow, RunReadError, RunRowRead, RunStatus, TerminalAction};
use crate::structured_end::{ClaimRelease, settle};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, SandboxViolations, TerminationIntent,
    status_from_stored, store_intent, stored_text,
};

/// Every statement under the run lock ends within this, so a slow one fails closed.
const STATEMENT_BUDGET: &str = "5000ms";

/// The answer when the run changed since it was looked up, or its attempt was replaced.
const CHANGED: &str = "agent run changed before its termination was recorded";

/// What ending the caller's run needs from the daemon.
pub struct SelfEnd {
    pub pool: Arc<Pool>,
    pub terminal: Arc<dyn RunTerminal>,
    pub delivery: Arc<dyn CompletionDelivery>,
    pub claims: Arc<dyn ClaimRelease>,
    pub sessions: StatusSink,
    pub machine_id: Uuid,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: Vec<Uuid>,
}

/// Owns admitted endings independently of the receiving tool call. The daemon must drain
/// this owner before retiring its write fence. Timed-out work keeps its durable stop intent.
pub struct SelfEndJobs(Mutex<Option<JoinSet<()>>>);

impl Default for SelfEndJobs {
    fn default() -> Self {
        Self(Mutex::new(Some(JoinSet::new())))
    }
}

impl SelfEndJobs {
    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut owner = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(jobs) = owner.as_mut() else {
            return false;
        };
        while let Some(result) = jobs.try_join_next() {
            report_job(result);
        }
        jobs.spawn(work);
        true
    }

    /// Closes admission and lets accepted jobs finish until the caller's shutdown deadline.
    pub async fn drain_until(&self, deadline: Instant) {
        let jobs = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut jobs) = jobs
            && timeout_at(deadline, async {
                while let Some(result) = jobs.join_next().await {
                    report_job(result);
                }
            })
            .await
            .is_err()
        {
            tracing::warn!(reason = "drain_deadline", "Self-end work did not drain");
            jobs.abort_all();
        }
    }
}

fn report_job(result: Result<(), JoinError>) {
    if let Err(error) = result {
        let reason = if error.is_cancelled() {
            "cancelled"
        } else {
            "panicked"
        };
        tracing::warn!(reason, "Self-end job stopped unexpectedly");
    }
}

/// Who is calling, as the request context names it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Caller {
    /// The run the server trusts the request to come from.
    pub run_id: Option<Uuid>,
    /// The calling session.
    pub session_id: Option<Uuid>,
}

/// What the daemon gathered about the run's exit.
pub struct EndFacts<'a> {
    pub exit: ExitFacts<'a>,
    /// The closed task's details, appended once to the run's result.
    pub close_details: Option<&'a str>,
    /// Tool calls, then turns.
    pub counters: [i32; 2],
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
}

struct EndOutput {
    result: ComposedResult,
    message: String,
    close_details: Option<String>,
    counters: [i32; 2],
    sandbox_violations: Option<SandboxViolations>,
}

/// Ends the caller's own run with the handoff in `arguments` and answers as the tool does.
pub async fn end_agent_run(
    jobs: &SelfEndJobs,
    execution: SelfEnd,
    caller: Caller,
    arguments: &Map<String, Value>,
    facts: &EndFacts<'_>,
) -> Value {
    let payload = match build_agent_end_payload(arguments) {
        Ok(payload) => payload,
        Err(error) => {
            return json!({"success": false, "error": error, "error_code": "invalid_handoff"});
        }
    };
    let run = match read_end_run(&execution.pool, caller).await {
        Ok(Ok(run)) => run,
        Ok(Err(answer)) => return answer,
        Err(_) => return json!({"success": false, "error": "agent run lookup failed"}),
    };
    if run.machine_id != execution.machine_id {
        return not_ported("Ending an agent's own run on another machine is not ported yet");
    }
    if run.terminal_id.is_none() {
        return not_ported(
            "Ending an agent's own run without a managed terminal is not ported yet",
        );
    }
    let run_id = run.id;
    let (result, message) = compose_exit(run_id, &facts.exit);
    let output = EndOutput {
        result,
        message,
        close_details: facts.close_details.map(str::to_owned),
        counters: facts.counters,
        sandbox_violations: facts.sandbox_violations,
    };
    let capture = execution.pool.effective_capture().apart();
    let (reply, answer) = oneshot::channel();
    if !jobs.spawn(capture.scope(async move {
        if let Some(answer) =
            record_and_finish(execution, caller, run, payload, output, &reply).await
        {
            let failed = answer["success"] != json!(true);
            if reply.send(answer).is_err() && failed {
                tracing::warn!(
                    reason = "unreceived_failure",
                    "Self-end job failed after disconnect"
                );
            }
        }
    })) {
        return failure(
            run_id,
            "Agent ending is shutting down",
            "self_end_shutting_down",
        );
    }
    answer.await.unwrap_or_else(|_| {
        failure(
            run_id,
            "Agent ending was interrupted",
            "self_end_interrupted",
        )
    })
}

/// Read the run authorized by the trusted tool context for collecting exit facts.
///
/// The end operation checks the binding again before it stores the handoff.
///
/// # Errors
///
/// Returns a storage error when the caller's run cannot be read.
pub async fn read_end_run(
    pool: &Pool,
    caller: Caller,
) -> Result<Result<AgentRunRow, Value>, RunReadError> {
    pool.transaction(None, async |tx| lookup(tx, caller).await)
        .await
}

async fn record_and_finish(
    execution: SelfEnd,
    caller: Caller,
    run: AgentRunRow,
    payload: AgentEndPayload,
    output: EndOutput,
    reply: &oneshot::Sender<Value>,
) -> Option<Value> {
    let intent = TerminationIntent {
        run_id: run.id,
        action: TerminalAction::Complete,
        reason: None,
        result_prefix: None,
    };
    let locked = execution
        .pool
        .fenced_transaction(None, async |tx| {
            lock(
                tx,
                execution.machine_id,
                caller,
                &run,
                &payload,
                &intent,
                reply,
            )
            .await
        })
        .await;
    let recorded = match locked {
        Ok(Locked::Recorded(recorded)) => *recorded,
        Ok(Locked::Answered(answer)) => return Some(answer),
        Err(Aborted::Disconnected) => return None,
        Err(Aborted::Stage(error)) => {
            return Some(failure(run.id, &error, "handoff_persistence_failed"));
        }
        Err(Aborted::Read(error)) => {
            return Some(stop_failure(run.id, &StopFailure::Storage(error)));
        }
    };
    Some(match finish(&execution, &intent, output, recorded).await {
        Ok(answer) => answer,
        Err(failed) => stop_failure(run.id, &failed),
    })
}

/// Finds the caller's run, or answers in Python's words.
async fn lookup(
    tx: &Transaction<'_>,
    caller: Caller,
) -> Result<Result<AgentRunRow, Value>, RunReadError> {
    let refused = |error: String| Ok(Err(json!({"success": false, "error": error})));
    let run_id = match (caller.run_id, caller.session_id) {
        (Some(run_id), _) => run_id,
        (None, None) => return refused("No active session context available".to_owned()),
        (None, Some(session)) => {
            let found = tx
                .query_opt(
                    "SELECT id FROM agent_runs WHERE child_session_id = $1
                     ORDER BY (status IN ('queued', 'running', 'pending')) DESC, created_at DESC
                     LIMIT 1",
                    &[&session],
                )
                .await?;
            match found {
                Some(row) => row
                    .try_get::<_, Uuid>(0)
                    .map_err(|_| RunReadError::Decode { column: "id" })?,
                None => return refused(format!("No agent found for session {session}")),
            }
        }
    };
    let Some(run) = HubRuns.run_row(tx, run_id).await? else {
        return refused(format!("Agent run {run_id} not found"));
    };
    if let (Some(session), Some(child)) = (caller.session_id, run.child_session_id)
        && child != session
    {
        return refused("Trusted agent run does not match the active session context".to_owned());
    }
    if run.child_session_id.is_none() {
        return Ok(Err(json!({
            "success": false,
            "error": "Agent run is missing its child or parent session boundary",
            "error_code": "invalid_agent_boundary",
        })));
    }
    Ok(Ok(run))
}

/// What the run lock decided.
enum Locked {
    /// The run's answer; whatever was staged first commits with it.
    Answered(Value),
    /// The intent is stored and the handoff staged.
    Recorded(Box<Recorded>),
}

struct Recorded {
    state: CaptureState,
    admitted: Admitted,
    /// The terminal incarnation read under the lock. Every host call is bound to it, and the
    /// ending stores only while the terminal row still holds it.
    incarnation: TerminalIncarnation,
    /// The terminal had exited under the lock, so the host is not called.
    exited: bool,
    handoff_id: Uuid,
}

/// Why the locked transaction rolled back.
enum Aborted {
    Disconnected,
    Read(RunReadError),
    Stage(String),
}

impl From<TransactionError> for Aborted {
    fn from(error: TransactionError) -> Self {
        Self::Read(error.into())
    }
}

impl From<RunReadError> for Aborted {
    fn from(error: RunReadError) -> Self {
        Self::Read(error)
    }
}

/// Locks the run and its terminal, checks them against the looked-up `run`, stages the
/// handoff and stores the intent. A run that changed since it was looked up writes nothing.
async fn lock(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    caller: Caller,
    run: &AgentRunRow,
    payload: &AgentEndPayload,
    intent: &TerminationIntent<'_>,
    reply: &oneshot::Sender<Value>,
) -> Result<Locked, Aborted> {
    tx.execute(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&STATEMENT_BUDGET],
    )
    .await?;
    let Some(row) = tx
        .query_opt(
            "SELECT status, terminal_id, started_at, child_session_id, parent_session_id,
                    machine_id
             FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run.id],
        )
        .await?
    else {
        return Ok(Locked::Answered(stop_failure(
            run.id,
            &StopFailure::NotFound,
        )));
    };
    let terminal_id: Option<Uuid> = row.get("terminal_id");
    let started_at: Option<SystemTime> = row.get("started_at");
    let child: Option<Uuid> = row.get("child_session_id");
    let parent: Uuid = row.get("parent_session_id");
    let terminal = match terminal_id {
        Some(terminal_id) => get_for_update(tx, terminal_id)
            .await
            .map_err(RunReadError::from)?,
        None => None,
    };
    let (Some(terminal_id), Some(child)) = (terminal_id, child) else {
        return Ok(Locked::Answered(failure(
            run.id,
            CHANGED,
            "capture_conflict",
        )));
    };
    if Some(terminal_id.to_string()) != run.terminal_id
        || started_at != run.started_at
        || Some(child) != run.child_session_id
        || caller.session_id.is_some_and(|session| session != child)
        || parent != run.parent_session_id
        || row.get::<_, Uuid>("machine_id") != run.machine_id
    {
        return Ok(Locked::Answered(failure(
            run.id,
            CHANGED,
            "capture_conflict",
        )));
    }
    let Some(terminal) = terminal else {
        return Err(Aborted::Read(RunReadError::Decode {
            column: "terminal_id",
        }));
    };
    // The run and terminal are locked. A disconnect before the first write leaves no handoff
    // or stop intent. After this check the job owns the recording and the resulting ending.
    if reply.is_closed() {
        return Err(Aborted::Disconnected);
    }
    let handoff_id = stage_agent_end_handoff(tx, run.id, child, parent, payload)
        .await
        .map_err(Aborted::Stage)?;
    let status = status_from_stored(row.get("status"))?;
    if !matches!(status, RunStatus::Pending | RunStatus::Running) {
        return Ok(Locked::Answered(stop_failure(
            run.id,
            &StopFailure::NotActive { status },
        )));
    }
    if terminal.machine_id != machine_id || terminal.agent_run_id != Some(run.id) {
        return Ok(Locked::Answered(failure(
            run.id,
            CHANGED,
            "capture_conflict",
        )));
    }
    let exited = match terminal.state {
        State::Exited => true,
        State::Pending | State::Live | State::Orphaned => false,
    };
    let state = match store_intent(tx, intent).await? {
        IntentOutcome::Recorded(state) => state,
        IntentOutcome::NotActive { .. } | IntentOutcome::NotFound => {
            return Ok(Locked::Answered(failure(
                run.id,
                CHANGED,
                "capture_conflict",
            )));
        }
    };
    let requested_at: Option<SystemTime> = tx
        .query_one(
            "SELECT termination_requested_at FROM agent_runs WHERE id = $1",
            &[&run.id],
        )
        .await?
        .get(0);
    Ok(Locked::Recorded(Box::new(Recorded {
        state,
        admitted: Admitted {
            terminal_id: Some(terminal_id),
            started_at,
            child_session: Some(Some(child)),
            requested_at: Some(requested_at),
        },
        incarnation: TerminalIncarnation::from(&terminal),
        exited,
        handoff_id,
    })))
}

/// Stops the locked incarnation, stores the run's ending while it is still the one admitted,
/// then releases its claim and hands its completion off.
async fn finish(
    execution: &SelfEnd,
    intent: &TerminationIntent<'_>,
    output: EndOutput,
    recorded: Recorded,
) -> Result<Value, StopFailure> {
    let run_id = intent.run_id;
    let bound = &recorded.incarnation;
    let stopped = if recorded.exited {
        StoppedTerminal {
            effect: StopEffect::AlreadyAbsent,
            captured: None,
        }
    } else {
        stop_recorded(
            &execution.pool,
            execution.terminal.as_ref(),
            intent,
            recorded.state,
            Some(&recorded.admitted),
            Some(bound),
        )
        .await
        .map_err(|failed| unbound(failed, bound.terminal_id))?
    };
    let EndOutput {
        result,
        message,
        close_details,
        counters,
        sandbox_violations,
    } = output;
    let termination = RunTermination {
        intent: *intent,
        terminal_reason: result.terminal_reason.as_deref(),
        close_details: close_details.as_deref(),
        counters,
        sandbox_violations,
        held_terminals: &execution.held_terminals,
    };
    let (ended, stored) = end_bound_run(
        &execution.pool,
        execution.sessions.clone(),
        &termination,
        &stopped,
        Some(&result),
        Some(&recorded.admitted),
        EndBinding::Terminal(bound),
    )
    .await?;
    // A run still active was not ended because it, or its terminal's attempt, changed since
    // the intent was recorded.
    if matches!(ended.status, RunStatus::Pending | RunStatus::Running) {
        return Err(StopFailure::CaptureConflict);
    }
    // Another writer ended it first: its ending stands, and nothing is released or delivered.
    if !ended.ended_here || ended.status == RunStatus::Queued {
        return Err(StopFailure::NotActive {
            status: ended.status,
        });
    }
    settle(
        execution.claims.as_ref(),
        execution.delivery.as_ref(),
        run_id,
        ended,
        stored,
        result,
        message,
    )
    .await;
    if ended.status != RunStatus::Success {
        return Ok(json!({
            "success": false,
            "run_id": run_id,
            "status": stored_text(ended.status),
            "error": "Self-termination did not complete with success status",
        }));
    }
    Ok(json!({
        "success": true,
        "run_id": run_id,
        "status": "success",
        "handoff_id": recorded.handoff_id,
    }))
}

/// A stop that outlived its terminal names the terminal, as Python's text does.
fn unbound(failed: StopFailure, terminal_id: Uuid) -> StopFailure {
    match failed {
        StopFailure::Stop(None) => StopFailure::Stop(Some(crate::effects::EffectFailure {
            code: format!("kill callback left terminal {terminal_id} alive"),
            stage: None,
        })),
        other => other,
    }
}

fn not_ported(error: &str) -> Value {
    json!({"success": false, "error": error, "error_code": "not_ported"})
}

fn failure(run_id: Uuid, error: &str, code: &str) -> Value {
    json!({"success": false, "run_id": run_id, "error": error, "error_code": code})
}

/// Python's `TerminationErrorCode` answer for a failed termination.
fn stop_failure(run_id: Uuid, failed: &StopFailure) -> Value {
    let (error, code) = match failed {
        StopFailure::NotFound => ("agent run not found".to_owned(), "capture_persist_failed"),
        StopFailure::NotActive { status } => (
            format!(
                "agent run already terminal (status={})",
                stored_text(*status)
            ),
            "already_terminal",
        ),
        StopFailure::Storage(_) => (
            "termination intent could not be stored".to_owned(),
            "capture_persist_failed",
        ),
        StopFailure::CaptureConflict | StopFailure::OtherAttempt => {
            (CHANGED.to_owned(), "capture_conflict")
        }
        StopFailure::NotDispatched => (
            "timed out acquiring capture lock".to_owned(),
            "capture_lock_timeout",
        ),
        StopFailure::Presence(failure) | StopFailure::Stop(Some(failure)) => {
            (failure.code.clone(), "kill_failed")
        }
        StopFailure::Stop(None) => (
            "kill callback left terminal alive".to_owned(),
            "kill_failed",
        ),
        StopFailure::StopUncertain => {
            ("terminal stop outcome is unknown".to_owned(), "kill_failed")
        }
        StopFailure::Ending(_) => (
            "terminal transition could not be stored".to_owned(),
            "terminal_transition_failed",
        ),
    };
    failure(run_id, &error, code)
}
