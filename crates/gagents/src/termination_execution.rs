//! What `stop_agent` and `kill_agent` do once [`crate::termination_requests`] admits them,
//! ported from `src/gobby/mcp_proxy/tools/agent_cancellation.py` for a run with a managed
//! terminal on this machine. Dormant: no production caller yet.
//!
//! The daemon caller owns what Python does around this: it refuses the call while the daemon
//! stops, and it cleans up after the run, including its task claim.

use std::time::SystemTime;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{State, get_for_update};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::capture::{
    EndBinding, EndedRun, RunTerminal, RunTermination, StopEffect, StopFailure, StoppedTerminal,
    TerminalIncarnation, end_bound_run, stop_recorded,
};
use crate::messaging::admission::DefinitionSource;
use crate::runs::completion::{CompletionDelivery, CompletionHandoff};
use crate::runs::{AgentRunRow, RunReadError, RunStatus, TerminalAction};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, TerminationIntent, bind_intent, status_from_stored,
    store_intent, stored_text,
};
use crate::termination_authority::{caller_may_terminate_in, not_owned_refusal};
use crate::termination_requests::{AdmittedKill, KillStatus};
use crate::watchdog_recovery::Failure as WatchdogFailure;

/// The reason a cancelled run stores, as Python's tools record it.
const USER_CANCELLED: &str = "user_cancelled";
/// The error a kill reported as an error stores ahead of the captured output.
const SELF_REPORTED_ERROR: &str = "Agent self-reported error";
/// The bound on each statement of the intent transaction, the run and terminal lock waits
/// included. It outlasts [`crate::capture::STOP_CEILING`], the longest a concurrent fenced
/// stop holds the run row.
const STATEMENT_BUDGET: &str = "5000ms";
/// Recovery's marks that it took over a parked run.
const PARKED_MARKERS: [&str; 3] = [
    "daemon_stop_resume_consumed_at",
    "daemon_stop_orphan_reap_started_at",
    "daemon_stop_orphan_reaped_at",
];

/// What ending a run needs from the daemon.
#[derive(Clone, Copy)]
pub struct Execution<'a> {
    pub pool: &'a Pool,
    pub definitions: &'a dyn DefinitionSource,
    pub terminal: &'a dyn RunTerminal,
    pub delivery: &'a dyn CompletionDelivery,
    pub sessions: &'a StatusSink,
    pub machine_id: Uuid,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

/// A case Python handles and this port does not yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotPorted {
    /// Ending the run means signalling a process that Python looks up.
    ProcessSignal,
    /// A daemon stop parked the run, so a kill asks for its processes to be reaped.
    ParkedRun,
    /// The run is on another machine and is stopped through its node.
    OtherMachine,
    /// A run that ends itself as a success.
    SelfCompletion,
}

/// Why nothing was stopped. The run and its terminal are untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    /// The caller lost the authority the request was admitted with.
    NotOwned,
    /// `stop_agent` takes only a pending or running run.
    NotActive {
        status: RunStatus,
    },
    NotPorted(NotPorted),
}

impl Refusal {
    /// The tool's answer.
    #[must_use]
    pub fn answer(self, run_id: Uuid) -> Value {
        let error = match self {
            Self::NotFound => format!("Agent run {run_id} not found"),
            Self::NotOwned => return not_owned_refusal(&run_id.to_string()),
            Self::NotActive { status } => {
                format!("Cannot stop agent in status: {}", stored_text(status))
            }
            Self::NotPorted(case) => {
                return json!({"success": false, "error": case.text(), "error_code": "not_ported"});
            }
        };
        json!({"success": false, "error": error})
    }
}

impl NotPorted {
    const fn text(self) -> &'static str {
        match self {
            Self::ProcessSignal => "Stopping an agent by process signal is not ported yet",
            Self::ParkedRun => "Killing an agent parked by a daemon stop is not ported yet",
            Self::OtherMachine => "Stopping an agent on another machine is not ported yet",
            Self::SelfCompletion => "Ending an agent's own run as a success is not ported yet",
        }
    }
}

/// A run this call or another writer ended, or the refusal. `Err` is a failure on the way.
pub type Executed = Result<Result<EndedRun, Refusal>, StopFailure>;

/// Cancels the run that [`crate::termination_requests::check_stop`] admitted.
///
/// # Errors
///
/// Returns the [`StopFailure`] that kept the run from being stopped or its ending from being
/// stored. A run that changed since it was admitted is a [`StopFailure::CaptureConflict`].
pub async fn stop_run(
    execution: Execution<'_>,
    caller: Option<Uuid>,
    run: &AgentRunRow,
) -> Executed {
    let request = Request {
        action: TerminalAction::Cancel,
        kill: false,
        idle_reason: None,
    };
    execute(execution, caller, run, request).await
}

/// Cancels or fails the run that [`crate::termination_requests::check_kill`] admitted. A run
/// that already ended with an exited terminal answers its stored ending.
///
/// # Errors
///
/// As [`stop_run`].
pub async fn kill_run(
    execution: Execution<'_>,
    caller: Option<Uuid>,
    kill: &AdmittedKill,
    debug: bool,
) -> Executed {
    if debug {
        return Ok(Err(Refusal::NotPorted(NotPorted::ProcessSignal)));
    }
    let action = match kill.status {
        KillStatus::Success => return Ok(Err(Refusal::NotPorted(NotPorted::SelfCompletion))),
        KillStatus::Cancelled => TerminalAction::Cancel,
        KillStatus::Error => TerminalAction::Fail,
    };
    let request = Request {
        action,
        kill: true,
        idle_reason: None,
    };
    execute(execution, caller, &kill.run, request).await
}

/// Finish an idle run through the same fenced capture, stop and settlement as
/// `stop_run` and `kill_run`. The watchdog has already established that the
/// session is idle and the observed turn is still eligible for recovery.
pub(crate) async fn finish_idle_run(
    execution: Execution<'_>,
    run: &AgentRunRow,
    failure: Option<WatchdogFailure>,
) -> Executed {
    let request = Request {
        action: failure.map_or(TerminalAction::Complete, |_| TerminalAction::Fail),
        kill: false,
        idle_reason: Some(failure.map_or("completed idle agent work", WatchdogFailure::reason)),
    };
    execute(execution, None, run, request).await
}

#[derive(Clone, Copy)]
struct Request {
    action: TerminalAction,
    /// `kill_agent`, which answers a finished run's stored ending.
    kill: bool,
    /// The native watchdog is allowed to settle a running, unparked run without a terminal.
    idle_reason: Option<&'static str>,
}

/// What the run lock decided.
enum Locked {
    Refused(Refusal),
    /// The run or its terminal is not the one admitted, so nothing was stored.
    Conflict,
    /// A finished run whose terminal exited.
    Finished(RunStatus),
    Recorded(Box<Recorded>),
}

struct Recorded {
    state: CaptureState,
    admitted: Admitted,
    /// The attempt read under the lock, which the host calls and the ending are bound to;
    /// `None` without a terminal.
    incarnation: Option<TerminalIncarnation>,
    /// The terminal had exited under the lock, so the host is not called.
    exited: bool,
    counters: [i32; 2],
}

async fn execute(
    execution: Execution<'_>,
    caller: Option<Uuid>,
    run: &AgentRunRow,
    request: Request,
) -> Executed {
    if run.machine_id != execution.machine_id {
        return Ok(Err(Refusal::NotPorted(NotPorted::OtherMachine)));
    }
    let reason = request.idle_reason.unwrap_or(match request.action {
        TerminalAction::Fail => SELF_REPORTED_ERROR,
        _ => USER_CANCELLED,
    });
    let intent = TerminationIntent {
        run_id: run.id,
        action: request.action,
        reason: Some(reason),
        result_prefix: None,
    };
    let locked = execution
        .pool
        .fenced_transaction(None, async |tx| {
            lock(tx, execution, caller, run, request, &intent).await
        })
        .await
        .map_err(StopFailure::Storage)?;
    let recorded = match locked {
        Locked::Refused(refusal) => return Ok(Err(refusal)),
        Locked::Conflict => return Err(StopFailure::CaptureConflict),
        Locked::Finished(status) => {
            deliver(execution, run.id, request).await;
            return Ok(Ok(EndedRun {
                status,
                ended_here: false,
                effect: StopEffect::AlreadyAbsent,
            }));
        }
        Locked::Recorded(recorded) => *recorded,
    };
    let stopped = match &recorded.incarnation {
        Some(bound) if !recorded.exited => {
            stop_recorded(
                execution.pool,
                execution.terminal,
                &intent,
                recorded.state,
                Some(&recorded.admitted),
                Some(bound),
            )
            .await?
        }
        _ => StoppedTerminal {
            effect: StopEffect::AlreadyAbsent,
            captured: None,
        },
    };
    let ending = RunTermination {
        intent,
        terminal_reason: request.idle_reason,
        close_details: None,
        counters: recorded.counters,
        sandbox_violations: None,
        held_terminals: execution.held_terminals,
    };
    let (ended, _) = end_bound_run(
        execution.pool,
        execution.sessions.clone(),
        &ending,
        &stopped,
        None,
        Some(&recorded.admitted),
        recorded
            .incarnation
            .as_ref()
            .map_or(EndBinding::Run, EndBinding::Terminal),
    )
    .await?;
    // A run still active was not ended because it, or its terminal's attempt, changed since
    // the intent was recorded.
    if matches!(ended.status, RunStatus::Pending | RunStatus::Running) {
        return Err(StopFailure::CaptureConflict);
    }
    deliver(execution, run.id, request).await;
    Ok(Ok(ended))
}

/// Holds the run and its terminal, checks them against the admitted row, decides the
/// caller's authority while they are held, and records the intent. Nothing is written
/// before the intent.
async fn lock(
    tx: &Transaction<'_>,
    execution: Execution<'_>,
    caller: Option<Uuid>,
    run: &AgentRunRow,
    request: Request,
    intent: &TerminationIntent<'_>,
) -> Result<Locked, RunReadError> {
    // Every statement from here ends within the budget, the two lock waits and the
    // definition read included, so a slow one fails closed and rolls back.
    tx.execute(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&STATEMENT_BUDGET],
    )
    .await?;
    let Some(row) = tx
        .query_opt(
            "SELECT status, terminal_id, started_at, child_session_id, parent_session_id,
                    machine_id, terminal_reason, resume_metadata_json, tool_calls_count, turns_used
             FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run.id],
        )
        .await?
    else {
        return Ok(Locked::Refused(Refusal::NotFound));
    };
    let terminal_id: Option<Uuid> = row.get("terminal_id");
    let started_at: Option<SystemTime> = row.get("started_at");
    let child: Option<Uuid> = row.get("child_session_id");
    let spawner: Uuid = row.get("parent_session_id");
    // Both locks are held before the authority is decided, so a revocation committed while
    // either was awaited refuses the stop. No other refusal comes before it.
    let terminal = match terminal_id {
        Some(terminal_id) => get_for_update(tx, terminal_id).await?,
        None => None,
    };
    if !caller_may_terminate_in(tx, execution.definitions, caller, spawner, child).await? {
        return Ok(Locked::Refused(Refusal::NotOwned));
    }
    if terminal_id.map(|id| id.to_string()) != run.terminal_id
        || started_at != run.started_at
        || child != run.child_session_id
        || spawner != run.parent_session_id
        || row.get::<_, Uuid>("machine_id") != run.machine_id
    {
        return Ok(Locked::Conflict);
    }
    let status = status_from_stored(row.get("status"))?;
    if request.idle_reason.is_some() && status != RunStatus::Running {
        return Ok(Locked::Refused(Refusal::NotActive { status }));
    }
    let active = matches!(status, RunStatus::Pending | RunStatus::Running);
    if !active && !request.kill {
        return Ok(Locked::Refused(Refusal::NotActive { status }));
    }
    if !active
        && parked(
            status,
            row.get("terminal_reason"),
            row.get("resume_metadata_json"),
        )
    {
        return Ok(Locked::Refused(Refusal::NotPorted(NotPorted::ParkedRun)));
    }
    let signal = Locked::Refused(Refusal::NotPorted(NotPorted::ProcessSignal));
    let (incarnation, exited) = match (terminal_id, terminal) {
        (Some(_), Some(terminal)) => {
            if terminal.machine_id != execution.machine_id || terminal.agent_run_id != Some(run.id)
            {
                return Ok(Locked::Conflict);
            }
            let exited = match terminal.state {
                State::Exited => true,
                State::Pending | State::Live => false,
                State::Orphaned => return Ok(signal),
            };
            (Some(TerminalIncarnation::from(&terminal)), exited)
        }
        (None, None) if request.idle_reason.is_some() => (None, false),
        _ => return Ok(signal),
    };
    if !active {
        return Ok(if exited || incarnation.is_none() {
            Locked::Finished(status)
        } else {
            signal
        });
    }
    let IntentOutcome::Recorded(state) = store_intent(tx, intent).await? else {
        return Ok(Locked::Conflict);
    };
    let requested_at = bind_intent(tx, run.id).await?;
    Ok(Locked::Recorded(Box::new(Recorded {
        state,
        admitted: Admitted {
            terminal_id,
            started_at,
            child_session: Some(child),
            requested_at: Some(requested_at),
        },
        incarnation,
        exited,
        counters: [
            row.get::<_, Option<i32>>("tool_calls_count")
                .unwrap_or_default(),
            row.get::<_, Option<i32>>("turns_used").unwrap_or_default(),
        ],
    })))
}

/// A run a daemon stop cancelled that recovery has not taken over, as Python's
/// `is_daemon_stop_parked` reads it.
pub(crate) fn parked(status: RunStatus, reason: Option<&str>, metadata: Option<Value>) -> bool {
    status == RunStatus::Cancelled
        && reason == Some("daemon_stop")
        && PARKED_MARKERS.iter().all(|marker| {
            !metadata
                .as_ref()
                .is_some_and(|value| truthy(&value[marker]))
        })
}

/// Python truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// Hands the stored ending to the run's waiters. A refusal, as while the daemon stops,
/// leaves the stored ending for them to read.
async fn deliver(execution: Execution<'_>, run_id: Uuid, request: Request) {
    let message =
        (request.action == TerminalAction::Fail).then(|| format!("Agent {run_id} failed"));
    let handoff = CompletionHandoff::Existing { run_id, message };
    let _refused = execution.delivery.deliver_completion(handoff).await;
}
