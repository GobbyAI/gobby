//! `end_agent_run`, and `kill_agent` with status success: an agent ends its own run, ported from
//! `src/gobby/mcp_proxy/tools/agents_lifecycle_tools.py` and `_complete_self_terminated_run`
//! in `src/gobby/mcp_proxy/tools/agents_termination.py`. Dormant: no production caller yet.
//!
//! The daemon caller owns what Python does around this: it gathers the exit facts and counters,
//! cleans up after the run and registers the tool.
//!
//! The run is checked against the row it was looked up as under its row lock, and the
//! handoff is staged only there. Every host call is bound to the terminal incarnation read
//! under that lock, and the ending stores only while the run is still the one admitted.
//! A managed terminal that is not proven gone keeps the run open. A run without one, or one
//! that keeps its terminal, ends as a success even when its process could not be stopped.
//! When another writer ends the run first, that ending stands and is handed off as stored.
//!
//! An admitted ending runs in a job of [`SelfEndJobs`], so it finishes when the caller goes away.
//!
//! One difference from Python: Python answers `kill_failed` "agent run has no terminal" when
//! the run's terminal row is gone. The terminal foreign key keeps a run from naming a missing
//! row, so a missing row under the lock answers as a storage failure.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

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
use crate::node_cancel::{CallerUser, NodeCancel, NodeStop};
use crate::run_process::RunProcesses;
use crate::runs::completion::{CompletionDelivery, ComposedResult, ExitFacts, compose_exit};
use crate::runs::store::HubRuns;
use crate::runs::{AgentRunRow, RunReadError, RunRowRead, RunStatus, TerminalAction};
use crate::structured_end::{ClaimRelease, settle};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, SandboxViolations, TerminationIntent, bind_intent,
    status_from_stored, store_intent, stored_text,
};
use crate::termination_execution::Refusal;
use crate::termination_execution::process::{Target, session_pid};
use crate::termination_requests::{AdmittedKill, KillSignal};

mod stops;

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
    pub stops: OwnStops,
}

/// How a run that ends itself is stopped where this machine's terminal host cannot stop it.
/// Every stop of another run takes [`crate::node_cancel::Reach`], whose user is always checked.
pub struct OwnStops {
    pub nodes: Arc<dyn NodeCancel>,
    /// Not checked for the calling session's own managed terminal, as in Python.
    pub user: CallerUser,
    pub processes: Arc<dyn RunProcesses>,
    /// How long a run may outlive SIGTERM before it is killed.
    pub grace: Duration,
}

/// Owns admitted endings independently of the receiving tool call. The daemon must drain
/// this owner before retiring its write fence. Work cut off at the deadline keeps its durable
/// stop intent only when it stops a managed terminal. A stop by process stores none, so work
/// cut off after its signal can leave the run active.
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

/// [`EndFacts`] composed into what the job stores and delivers.
struct EndOutput {
    result: ComposedResult,
    message: String,
    close_details: Option<String>,
    counters: [i32; 2],
    sandbox_violations: Option<SandboxViolations>,
}

/// Ends `caller`'s own run as a success, without a handoff, and answers as the kill tool does.
/// `caller` is the session of the authenticated request, never an argument of it. `debug`
/// signals the run's process with the admitted signal and leaves its terminal open.
pub async fn kill_own_run(
    jobs: &SelfEndJobs,
    execution: SelfEnd,
    caller: Option<Uuid>,
    kill: AdmittedKill,
    debug: bool,
    facts: &EndFacts<'_>,
) -> Value {
    let run = kill.run;
    if caller.is_none() || caller != run.child_session_id {
        return Refusal::SuccessOfAnother.answer(run.id);
    }
    let request = Request {
        payload: None,
        signal: kill.signal,
        debug,
    };
    match end_own_run(jobs, execution, run, request, facts).await {
        Ok(ended) => ended.answer,
        Err(answer) => answer,
    }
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
    let run_id = run.id;
    let request = Request {
        payload: Some(payload),
        signal: KillSignal::Term,
        debug: false,
    };
    let ended = match end_own_run(jobs, execution, run, request, facts).await {
        Ok(ended) => ended,
        Err(answer) => return answer,
    };
    if ended.status != RunStatus::Success {
        return json!({
            "success": false,
            "run_id": run_id,
            "status": stored_text(ended.status),
            "error": "Self-termination did not complete with success status",
        });
    }
    json!({
        "success": true,
        "run_id": run_id,
        "status": "success",
        "handoff_id": ended.handoff_id,
    })
}

/// What the tool asked for.
struct Request {
    /// The handoff to stage, which only `end_agent_run` has.
    payload: Option<AgentEndPayload>,
    /// For a run that is stopped by its process.
    signal: KillSignal,
    /// Leaves the terminal open.
    debug: bool,
}

/// A run that ended, here or before.
struct Ended {
    status: RunStatus,
    handoff_id: Option<Uuid>,
    /// The kill tool's answer.
    answer: Value,
}

/// Ends `run`, which the caller was proven to be, in a job of `jobs`, or answers why it stays
/// as it is.
async fn end_own_run(
    jobs: &SelfEndJobs,
    execution: SelfEnd,
    run: AgentRunRow,
    request: Request,
    facts: &EndFacts<'_>,
) -> Result<Ended, Value> {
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
        if let Some(ended) = record_and_finish(execution, run, request, output, &reply).await {
            let failed = !matches!(&ended, Ok(ended) if ended.status == RunStatus::Success);
            if reply.send(ended).is_err() && failed {
                tracing::warn!(
                    reason = "unreceived_failure",
                    "Self-end job failed after disconnect"
                );
            }
        }
    })) {
        return Err(failure(
            run_id,
            "Agent ending is shutting down",
            "self_end_shutting_down",
        ));
    }
    answer.await.unwrap_or_else(|_| {
        Err(failure(
            run_id,
            "Agent ending was interrupted",
            "self_end_interrupted",
        ))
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

/// The job's work. `None` when the caller went away before anything was recorded.
async fn record_and_finish(
    execution: SelfEnd,
    run: AgentRunRow,
    request: Request,
    output: EndOutput,
    reply: &oneshot::Sender<Result<Ended, Value>>,
) -> Option<Result<Ended, Value>> {
    let intent = TerminationIntent {
        run_id: run.id,
        action: TerminalAction::Complete,
        reason: None,
        result_prefix: None,
    };
    let locked = execution
        .pool
        .fenced_transaction(None, async |tx| {
            lock(tx, &execution, &run, &request, &intent, reply).await
        })
        .await;
    let recorded = match locked {
        Ok(Locked::Recorded(recorded)) => *recorded,
        Ok(Locked::Answered(answer)) => return Some(Err(answer)),
        Err(Aborted::Disconnected) => return None,
        Err(Aborted::Stage(error)) => {
            return Some(Err(failure(run.id, &error, "handoff_persistence_failed")));
        }
        Err(Aborted::Read(error)) => {
            return Some(Err(stop_failure(run.id, &StopFailure::Storage(error))));
        }
    };
    let ended = finish(&execution, &run, &intent, request.signal, output, recorded).await;
    Some(ended.map_err(|failed| stop_failure(run.id, &failed)))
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
    /// The run may end, and its handoff is staged.
    Recorded(Box<Recorded>),
}

struct Recorded {
    admitted: Admitted,
    handoff_id: Option<Uuid>,
    way: Way,
}

/// How the run is stopped. A terminal is the incarnation read under the lock: every stop is
/// bound to it, and the ending stores only while the terminal row still holds it.
enum Way {
    /// By this machine's terminal host, with the intent stored. `None` once the terminal had
    /// exited, so the host is not called.
    Host(TerminalIncarnation, Option<CaptureState>),
    /// By the node of the run's machine, with the intent stored: a report of the dead terminal
    /// that arrives before its reply leaves the run to this call.
    Node(TerminalIncarnation),
    /// By a signal to its process, which leaves a terminal open.
    Process(Box<Target>),
    /// The same through its node, or why no command is sent.
    NodeProcess(Result<NodeStop, Refusal>),
}

/// Why the locked transaction rolled back.
enum Aborted {
    /// The caller went away before the first write.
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
/// handoff and decides how the run is stopped. A run that changed since it was looked up
/// writes nothing. The caller was proven to be `run`, so the locked row must still name the
/// same child session.
async fn lock(
    tx: &Transaction<'_>,
    execution: &SelfEnd,
    run: &AgentRunRow,
    request: &Request,
    intent: &TerminationIntent<'_>,
    reply: &oneshot::Sender<Result<Ended, Value>>,
) -> Result<Locked, Aborted> {
    let changed = || {
        Ok(Locked::Answered(failure(
            run.id,
            CHANGED,
            "capture_conflict",
        )))
    };
    tx.execute(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&STATEMENT_BUDGET],
    )
    .await?;
    let Some(row) = tx
        .query_opt(
            "SELECT status, terminal_id, started_at, child_session_id, parent_session_id,
                    machine_id, provider, pid, termination_requested_at,
                    (SELECT terminal_context FROM sessions
                     WHERE sessions.id = agent_runs.child_session_id) AS terminal_context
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
    let Some(child) = child else {
        return changed();
    };
    if terminal_id.map(|id| id.to_string()) != run.terminal_id
        || started_at != run.started_at
        || Some(child) != run.child_session_id
        || parent != run.parent_session_id
        || row.get::<_, Uuid>("machine_id") != run.machine_id
    {
        return changed();
    }
    if terminal_id.is_some() && terminal.is_none() {
        return Err(Aborted::Read(RunReadError::Decode {
            column: "terminal_id",
        }));
    }
    // The run and its terminal are locked. A disconnect before this leaves no handoff, intent
    // or signal. After it the job owns the recording and the resulting ending.
    if reply.is_closed() {
        return Err(Aborted::Disconnected);
    }
    let handoff_id = match &request.payload {
        Some(payload) => Some(
            stage_agent_end_handoff(tx, run.id, child, parent, payload)
                .await
                .map_err(Aborted::Stage)?,
        ),
        None => None,
    };
    let status = status_from_stored(row.get("status"))?;
    let closing = terminal.as_ref().filter(|_| !request.debug);
    if closing.is_some() && !matches!(status, RunStatus::Pending | RunStatus::Running) {
        return Ok(Locked::Answered(stop_failure(
            run.id,
            &StopFailure::NotActive { status },
        )));
    }
    if terminal.as_ref().is_some_and(|terminal| {
        terminal.machine_id != run.machine_id || terminal.agent_run_id != Some(run.id)
    }) {
        return changed();
    }
    let mut admitted = Admitted {
        terminal_id,
        started_at,
        child_session: Some(Some(child)),
        requested_at: Some(row.get("termination_requested_at")),
        terminal_attempt: None,
    };
    let here = run.machine_id == execution.machine_id;
    let way = match closing {
        Some(terminal) if here => {
            let IntentOutcome::Recorded(state) = store_intent(tx, intent).await? else {
                return changed();
            };
            bind_intent(tx, run.id).await?;
            // Another writer's ending clears the request time. The terminal is still stopped.
            admitted.requested_at = None;
            let running = match terminal.state {
                State::Exited => None,
                State::Pending | State::Live | State::Orphaned => Some(state),
            };
            Way::Host(TerminalIncarnation::from(terminal), running)
        }
        Some(terminal) => {
            if !matches!(store_intent(tx, intent).await?, IntentOutcome::Recorded(_)) {
                return changed();
            }
            bind_intent(tx, run.id).await?;
            // Its node may already have stopped the run when another request is stored.
            admitted.requested_at = None;
            Way::Node(TerminalIncarnation::from(terminal))
        }
        None if here => {
            let context: Option<Value> = row.get("terminal_context");
            Way::Process(Box::new(Target {
                admitted,
                status,
                // Only a kill of another run asks for a parked run's reap.
                parked: false,
                counters: [0, 0],
                provider: row.get("provider"),
                session: Some(child),
                pid: row.get("pid"),
                session_pid: session_pid(context.as_ref()),
            }))
        }
        None => {
            let signal = request.signal;
            Way::NodeProcess(stops::node_signal(tx, execution, run, terminal_id, signal).await?)
        }
    };
    Ok(Locked::Recorded(Box::new(Recorded {
        admitted,
        handoff_id,
        way,
    })))
}

/// Stops the run the way the lock decided, stores its ending while it is still the one
/// admitted, then releases its claim and hands its completion off.
async fn finish(
    execution: &SelfEnd,
    run: &AgentRunRow,
    intent: &TerminationIntent<'_>,
    signal: KillSignal,
    output: EndOutput,
    recorded: Recorded,
) -> Result<Ended, StopFailure> {
    let run_id = run.id;
    let Recorded {
        admitted,
        handoff_id,
        way,
    } = recorded;
    let mut stopped = StoppedTerminal {
        effect: StopEffect::AlreadyAbsent,
        captured: None,
    };
    let mut answer = json!({"terminal_killed": true});
    // The terminal that closes with the run, and whether its node closed it.
    let mut closed = None;
    match way {
        Way::Host(bound, state) => {
            if let Some(state) = state {
                stopped = stop_recorded(
                    &execution.pool,
                    execution.terminal.as_ref(),
                    intent,
                    state,
                    &admitted,
                    Some(&bound),
                )
                .await
                .map_err(|failed| unbound(failed, bound.terminal_id))?;
            }
            closed = Some((bound, false));
        }
        Way::Node(bound) => {
            stopped.effect = stops::through_node(execution, run_id, run.machine_id, &bound).await?;
            closed = Some((bound, true));
        }
        Way::Process(target) => {
            answer = stops::signal_process(execution, run_id, &target, signal).await;
        }
        Way::NodeProcess(command) => {
            answer = stops::signal_through_node(execution, run_id, command).await;
        }
    }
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
        held_terminals: if closed.is_some() {
            execution.held_terminals.as_slice()
        } else {
            admitted.terminal_id.as_slice()
        },
    };
    let (ended, stored) = if let Some((bound, true)) = &closed {
        stops::end_stopped_by_node(execution, &termination, &stopped, &result, &admitted, bound)
            .await?
    } else {
        end_bound_run(
            &execution.pool,
            execution.sessions.clone(),
            &termination,
            &stopped,
            Some(&result),
            Some(&admitted),
            match &closed {
                Some((bound, _)) => EndBinding::Terminal(bound),
                None => EndBinding::Run,
            },
        )
        .await?
    };
    // A run still active was not ended because it, or its terminal's attempt, changed since
    // the intent was recorded.
    if matches!(ended.status, RunStatus::Pending | RunStatus::Running) {
        return Err(StopFailure::CaptureConflict);
    }
    // An ending stored by another writer stands, and is handed off as Python does.
    let has_ended = matches!(
        ended.status,
        RunStatus::Success | RunStatus::Error | RunStatus::Timeout | RunStatus::Cancelled
    );
    if !has_ended && closed.is_some() {
        return Err(StopFailure::NotActive {
            status: ended.status,
        });
    }
    let succeeded = ended.status == RunStatus::Success;
    answer["success"] = json!(true);
    answer["run_id"] = json!(run_id);
    answer["status"] = json!(stored_text(ended.status));
    if let Some(error) = stored.error.as_deref().filter(|error| !error.is_empty())
        && !succeeded
    {
        answer["error"] = json!(error);
    }
    let composed = result.terminal_reason.as_ref().filter(|_| succeeded);
    if let Some(reason) = stored.terminal_reason.as_ref().or(composed) {
        answer["terminal_reason"] = json!(reason);
    }
    if !ended.ended_here && closed.is_none() {
        answer["noop"] = json!(true);
    }
    if has_ended {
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
    }
    Ok(Ended {
        status: ended.status,
        handoff_id,
        answer,
    })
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
        StopFailure::CaptureConflict
        | StopFailure::OtherAttempt
        | StopFailure::WatchdogIneligible => (CHANGED.to_owned(), "capture_conflict"),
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
