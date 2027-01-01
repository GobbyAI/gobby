//! What `stop_agent` and `kill_agent` do once [`crate::termination_requests`] admits them,
//! ported from `src/gobby/mcp_proxy/tools/agent_cancellation.py` for a run with a managed
//! terminal on this machine, or a run its node stops. Dormant: no production caller yet.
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
    EndAdmission, EndBinding, EndedRun, RunTerminal, RunTermination, StopEffect, StopFailure,
    StoppedTerminal, TerminalIncarnation, end_bound_run, end_watchdog_run, stop_recorded_guarded,
};
use crate::messaging::admission::DefinitionSource;
use crate::node_cancel::{CallerUser, NodeSignal, NodeStop, Reach};
use crate::run_process::{FoundVia, ProcessStop, Processes};
use crate::runs::completion::{CompletionDelivery, CompletionHandoff};
use crate::runs::relaunch::{RelaunchError, reap};
use crate::runs::{AgentRunRow, RunReadError, RunStatus, TerminalAction};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, TerminationIntent, bind_intent, idle_termination_lock,
    status_from_stored, store_intent, stored_text,
};
use crate::termination_authority::{caller_may_terminate_in, not_owned_refusal};
use crate::termination_requests::{AdmittedKill, KillSignal, KillStatus};
use crate::watchdog_recovery::Failure as WatchdogFailure;

mod http_cancel;
pub(crate) mod process;
pub(crate) mod remote;

pub use http_cancel::{HttpCancel, cancel_over_http};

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

/// Why the run was not ended. The run and its terminal are untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    /// The caller lost the authority the request was admitted with.
    NotOwned,
    /// The caller's user does not own the run's machine, or the caller reaches only this one.
    MachineNotOwned,
    /// `stop_agent` takes only a pending or running run.
    NotActive {
        status: RunStatus,
    },
    /// A node stops a run by its terminal, and this run has none.
    NoTerminal,
    /// A node accepts only TERM and KILL.
    UnsupportedSignal,
    /// The node answered that the run is still there.
    NotStopped {
        machine_id: Uuid,
    },
    /// The node's answer was not a cancel result.
    ReplyLost {
        machine_id: Uuid,
    },
    /// The node command failed.
    NodeFailed {
        code: String,
    },
    /// The pid found for the run is not provably its process.
    ProcessMismatch {
        pid: i32,
        found_via: FoundVia,
        /// It was the run's process until it got SIGTERM.
        after_term: bool,
    },
    /// The run's process outlived SIGKILL.
    ProcessAlive {
        pid: i32,
        found_via: FoundVia,
    },
    /// The operating system does not let this daemon signal the run's process.
    ProcessDenied {
        pid: i32,
    },
    /// Only [`crate::self_end::kill_own_run`] ends a run as a success.
    SuccessOfAnother,
}

impl Refusal {
    /// The tool's answer.
    #[must_use]
    pub fn answer(self, run_id: Uuid) -> Value {
        let coded =
            |error: &str, code: &str| json!({"success": false, "error": error, "error_code": code});
        let of_process = |pid: i32, problem: &str, found_via: FoundVia| {
            json!({
                "success": false,
                "error": format!("PID {pid} {problem}"),
                "pid": pid,
                "found_via": found_via.name(),
            })
        };
        let error = match self {
            Self::NotFound => format!("Agent run {run_id} not found"),
            Self::NotOwned => return not_owned_refusal(&run_id.to_string()),
            Self::MachineNotOwned => return coded("machine_not_owned", "machine_not_owned"),
            Self::NotActive { status } => {
                format!("Cannot stop agent in status: {}", stored_text(status))
            }
            Self::NoTerminal => return coded("agent run has no terminal", "no_terminal"),
            Self::UnsupportedSignal => {
                return coded(
                    "An agent on another machine can only be stopped with TERM or KILL",
                    "unsupported_signal",
                );
            }
            Self::NotStopped { machine_id } => {
                return coded(
                    &format!("Node machine {machine_id} did not stop run {run_id}"),
                    "not_stopped",
                );
            }
            Self::ReplyLost { machine_id } => {
                return coded(
                    &format!("Node machine {machine_id} sent an unreadable cancel reply"),
                    "node_reply_lost",
                );
            }
            Self::NodeFailed { code } => return coded(&code, &code),
            Self::ProcessMismatch {
                pid,
                found_via,
                after_term,
            } => {
                let problem = if after_term {
                    "no longer matches agent identity"
                } else {
                    "does not match agent identity"
                };
                return of_process(pid, problem, found_via);
            }
            Self::ProcessAlive { pid, found_via } => {
                return of_process(pid, "still alive after SIGKILL", found_via);
            }
            Self::ProcessDenied { pid } => format!("No permission to signal PID {pid}"),
            Self::SuccessOfAnother => {
                "status='success' is only allowed for self-termination".to_owned()
            }
        };
        json!({"success": false, "error": error})
    }
}

/// A run this call or another writer ended, or the refusal. `Err` is a failure on the way.
pub type Executed = Result<Result<EndedRun, Refusal>, StopFailure>;

/// A run that a tool stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedRun {
    pub ended: EndedRun,
    /// What became of the run's process, when the stop went to it and not to a host or a node.
    pub process: Option<ProcessStop>,
}

/// As [`Executed`], with what the tool answers about the run's process.
pub type Stopped = Result<Result<StoppedRun, Refusal>, StopFailure>;

/// Cancels the run that [`crate::termination_requests::check_stop`] admitted. `reach` is
/// `None` for a caller that admits only runs of this machine, and refuses every other run.
/// `processes` are this machine's, for a run its terminal host cannot stop.
///
/// # Errors
///
/// Returns the [`StopFailure`] that kept the run from being stopped or its ending from being
/// stored. A run that changed since it was admitted is a [`StopFailure::CaptureConflict`].
pub async fn stop_run(
    execution: Execution<'_>,
    reach: Option<Reach<'_>>,
    processes: Processes<'_>,
    caller: Option<Uuid>,
    run: &AgentRunRow,
) -> Stopped {
    let request = Request {
        action: TerminalAction::Cancel,
        signal: KillSignal::Term,
        close_terminal: true,
        kill: false,
        stop: true,
        idle_reason: None,
        provider: None,
    };
    execute(
        execution,
        reach,
        Some(processes),
        caller,
        run,
        request,
        &mut async || true,
    )
    .await
}

fn without_process(ended: EndedRun) -> StoppedRun {
    StoppedRun {
        ended,
        process: None,
    }
}

/// How [`kill_run`] ends a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillMode {
    /// Signal the process and leave its terminal open.
    pub debug: bool,
    /// End the run as well. Without it, a kill through a process or a node stores no ending.
    pub stop: bool,
}

/// Cancels or fails the run that [`crate::termination_requests::check_kill`] admitted. A run
/// that already ended with an exited terminal answers its stored ending. A run a daemon stop
/// parked keeps its ending too, and its reap is requested, which hands that ending out.
///
/// # Errors
///
/// As [`stop_run`].
pub async fn kill_run(
    execution: Execution<'_>,
    reach: Option<Reach<'_>>,
    processes: Processes<'_>,
    caller: Option<Uuid>,
    kill: &AdmittedKill,
    mode: KillMode,
) -> Stopped {
    let action = match kill.status {
        KillStatus::Success => return Ok(Err(Refusal::SuccessOfAnother)),
        KillStatus::Cancelled => TerminalAction::Cancel,
        KillStatus::Error => TerminalAction::Fail,
    };
    let request = Request {
        action,
        signal: kill.signal,
        close_terminal: !mode.debug,
        kill: true,
        stop: mode.stop,
        idle_reason: None,
        provider: None,
    };
    execute(
        execution,
        reach,
        Some(processes),
        caller,
        &kill.run,
        request,
        &mut async || true,
    )
    .await
}

/// Finish an idle run through the same fenced capture, stop and settlement as
/// `stop_run` and `kill_run`. The watchdog has already established that the
/// session is idle and the observed turn is still eligible for recovery.
pub(crate) async fn finish_idle_run(
    execution: Execution<'_>,
    run: &AgentRunRow,
    failure: Option<WatchdogFailure>,
    provider: Option<ProviderEnding<'_>>,
    still_eligible: &mut impl AsyncFnMut() -> bool,
) -> Executed {
    // Reconciliation can adopt the intent after a process exit. It cannot
    // dispatch while this watchdog attempt still owns a possible withdrawal.
    let Some(_owner) = execution
        .pool
        .try_locked_dedicated_session(&idle_termination_lock(run.id))
        .await
        .map_err(|error| StopFailure::Storage(error.into()))?
    else {
        return Err(StopFailure::CaptureConflict);
    };
    let request = Request {
        action: failure.map_or(TerminalAction::Complete, |_| TerminalAction::Fail),
        signal: KillSignal::Term,
        close_terminal: true,
        kill: false,
        stop: true,
        idle_reason: Some(failure.map_or("completed idle agent work", WatchdogFailure::reason)),
        provider,
    };
    let stopped = execute(execution, None, None, None, run, request, still_eligible).await?;
    Ok(stopped.map(|stopped| stopped.ended))
}

#[derive(Clone, Copy)]
pub(crate) struct ProviderEnding<'a> {
    pub(crate) startup: Option<&'a TerminalIncarnation>,
    pub(crate) error: &'a str,
}

#[derive(Clone, Copy)]
struct Request<'a> {
    action: TerminalAction,
    /// What a node sends the run. This machine's host decides its own stop.
    signal: KillSignal,
    /// False keeps the terminal, and stops a run of this machine through its process alone.
    close_terminal: bool,
    /// `kill_agent`, which answers a finished run's stored ending.
    kill: bool,
    /// False stores no ending for an open run whose process or node was asked to stop it.
    stop: bool,
    /// The native watchdog is allowed to settle a running run without a terminal.
    idle_reason: Option<&'static str>,
    /// The provider error the native watchdog saw, and the attempt it failed while starting.
    provider: Option<ProviderEnding<'a>>,
}

/// What the run lock decided.
enum Locked {
    Refused(Refusal),
    /// The run or its terminal is not the one admitted, so nothing was stored.
    Conflict,
    /// A finished run whose terminal exited.
    Finished {
        status: RunStatus,
        parked: bool,
    },
    Recorded(Box<Recorded>),
    /// A run on another machine. Nothing was stored.
    Remote(Remote),
    /// A run that only its process can stop. Nothing was stored: a pending intent would turn
    /// a later ordinary exit into a cancelled run if the stop failed.
    Process(Box<process::Target>),
}

struct Remote {
    signal: NodeSignal,
    /// The attempt the ending is bound to.
    terminal: TerminalIncarnation,
    /// A daemon stop parked the run.
    parked: bool,
    /// The status of an open run that gets no ending, because the request does not stop it.
    open: Option<RunStatus>,
    counters: [i32; 2],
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
    reach: Option<Reach<'_>>,
    processes: Option<Processes<'_>>,
    caller: Option<Uuid>,
    run: &AgentRunRow,
    request: Request<'_>,
    still_eligible: &mut impl AsyncFnMut() -> bool,
) -> Stopped {
    if run.machine_id != execution.machine_id && reach.is_none() {
        return Ok(Err(Refusal::MachineNotOwned));
    }
    let user = reach.map_or(CallerUser::Unbound, |reach| reach.user);
    let reason = request.idle_reason.unwrap_or(match request.action {
        TerminalAction::Fail => SELF_REPORTED_ERROR,
        _ => USER_CANCELLED,
    });
    let intent = TerminationIntent {
        run_id: run.id,
        action: request.action,
        reason: Some(if request.action == TerminalAction::Fail {
            request.provider.map_or(reason, |provider| provider.error)
        } else {
            reason
        }),
        result_prefix: None,
    };
    let locked = execution
        .pool
        .fenced_transaction(None, async |tx| {
            lock(tx, execution, caller, user, run, request, &intent).await
        })
        .await
        .map_err(StopFailure::Storage)?;
    let ending = |counters, held_terminals| RunTermination {
        intent,
        terminal_reason: request.idle_reason,
        close_details: None,
        counters,
        sandbox_violations: None,
        held_terminals,
    };
    let recorded = match locked {
        Locked::Refused(refusal) => return Ok(Err(refusal)),
        Locked::Conflict => return Err(StopFailure::CaptureConflict),
        Locked::Finished { status, parked } => {
            settle(execution, run.id, request, parked).await?;
            return Ok(Ok(without_process(EndedRun {
                status,
                ended_here: false,
                effect: StopEffect::AlreadyAbsent,
            })));
        }
        Locked::Remote(locked) => {
            let Some(reach) = reach else {
                return Ok(Err(Refusal::MachineNotOwned));
            };
            let terminal_id = locked.terminal.terminal_id;
            let stop = NodeStop {
                machine_id: run.machine_id,
                run_id: run.id,
                terminal_id,
                signal: locked.signal,
                close_terminal: request.close_terminal,
            };
            let kept = [terminal_id];
            let held = if request.close_terminal {
                execution.held_terminals
            } else {
                kept.as_slice()
            };
            let ending = ending(locked.counters, held);
            let (bound, open) = (&locked.terminal, locked.open);
            let ended = remote::stop(execution, reach.nodes, stop, bound, open, &ending).await?;
            if ended.is_ok() && open.is_none() {
                settle(execution, run.id, request, locked.parked).await?;
            }
            return Ok(ended.map(without_process));
        }
        Locked::Process(target) => {
            // The watchdog leaves such a run to the health sweep.
            let Some(processes) = processes else {
                return Err(StopFailure::CaptureConflict);
            };
            let close_terminal = request.close_terminal;
            let stop = process::stop(processes, &target, request.signal, close_terminal);
            let process = match stop.await {
                Ok(process) => process,
                Err(refusal) => return Ok(Err(refusal)),
            };
            let stopped = StoppedTerminal {
                effect: match process {
                    ProcessStop::Signalled { .. } => StopEffect::Killed,
                    _ => StopEffect::AlreadyAbsent,
                },
                captured: None,
            };
            let held = match &target.admitted.terminal_id {
                Some(kept) if !close_terminal => std::slice::from_ref(kept),
                _ => execution.held_terminals,
            };
            let ending = ending(target.counters, held);
            let kept = EndedRun {
                status: target.status,
                ended_here: false,
                effect: stopped.effect,
            };
            let open = matches!(target.status, RunStatus::Pending | RunStatus::Running);
            let ended = if target.parked {
                request_reap(execution, run.id).await?;
                kept
            } else if open && !request.stop {
                kept
            } else {
                let admitted = &target.admitted;
                // Bound to the run alone, as Python's `kill_agent`
                // (`src/gobby/agents/kill.py:388`), which never reads the terminal's attempt.
                // Python replaces an attempt only while its terminal is pending without a host
                // terminal (`src/gobby/storage/terminal_settlement.py:530`), and ends the run
                // then too.
                end(
                    execution,
                    &ending,
                    &stopped,
                    admitted,
                    EndBinding::Run,
                    request,
                )
                .await?
            };
            return Ok(Ok(StoppedRun {
                ended,
                process: Some(process),
            }));
        }
        Locked::Recorded(recorded) => *recorded,
    };
    let stopped = match &recorded.incarnation {
        Some(bound) if !recorded.exited => {
            stop_recorded_guarded(
                execution.pool,
                execution.terminal,
                &intent,
                recorded.state,
                Some(&recorded.admitted),
                Some(bound),
                still_eligible,
            )
            .await
        }
        _ => Ok((
            StoppedTerminal {
                effect: StopEffect::AlreadyAbsent,
                captured: None,
            },
            false,
        )),
    };
    let (stopped, dispatched) = match stopped {
        Err(failure @ (StopFailure::WatchdogIneligible | StopFailure::NotDispatched))
            if request.idle_reason.is_some() =>
        {
            withdraw_idle_intent(execution.pool, &intent, &recorded.admitted).await?;
            return Err(failure);
        }
        result => result?,
    };
    let ending = ending(recorded.counters, execution.held_terminals);
    let binding = recorded
        .incarnation
        .as_ref()
        .map_or(EndBinding::Run, EndBinding::Terminal);
    let ended = if request.idle_reason.is_some() {
        let admission = EndAdmission {
            run: Some(&recorded.admitted),
            binding,
            classified_provider_error: request.provider.is_some()
                && request.action == TerminalAction::Fail,
            check_eligibility: !dispatched,
        };
        let ended = end_watchdog_run(
            execution.pool,
            execution.sessions.clone(),
            &ending,
            &stopped,
            admission,
            still_eligible,
        )
        .await;
        if matches!(ended, Err(StopFailure::WatchdogIneligible)) {
            withdraw_idle_intent(execution.pool, &ending.intent, &recorded.admitted).await?;
        }
        hand_out(execution, run.id, ended?, request).await?
    } else {
        let admitted = &recorded.admitted;
        end(execution, &ending, &stopped, admitted, binding, request).await?
    };
    Ok(Ok(without_process(ended)))
}

/// Stores the ending of a stopped run and hands it out, unless the run is no longer the one
/// `admitted` names, or its terminal the attempt `binding` names. A run that another writer
/// ended keeps its ending.
async fn end(
    execution: Execution<'_>,
    ending: &RunTermination<'_>,
    stopped: &StoppedTerminal,
    admitted: &Admitted,
    binding: EndBinding<'_>,
    request: Request<'_>,
) -> Result<EndedRun, StopFailure> {
    let (ended, _) = end_bound_run(
        execution.pool,
        execution.sessions.clone(),
        ending,
        stopped,
        None,
        Some(admitted),
        binding,
    )
    .await?;
    hand_out(execution, ending.intent.run_id, ended, request).await
}

/// Hands out a stored ending. A run still active was not ended because it, or its terminal's
/// attempt, changed since it was admitted.
async fn hand_out(
    execution: Execution<'_>,
    run_id: Uuid,
    ended: EndedRun,
    request: Request<'_>,
) -> Result<EndedRun, StopFailure> {
    if matches!(ended.status, RunStatus::Pending | RunStatus::Running) {
        return Err(StopFailure::CaptureConflict);
    }
    deliver(execution, run_id, request).await;
    Ok(ended)
}

/// Only a watchdog intent that received a definitive pre-dispatch refusal can be withdrawn.
async fn withdraw_idle_intent(
    pool: &Pool,
    intent: &TerminationIntent<'_>,
    admitted: &Admitted,
) -> Result<(), StopFailure> {
    let cleared = pool
        .fenced_transaction(None, async |tx| -> Result<_, RunReadError> {
            let changed = tx
                .execute(
                    "UPDATE agent_runs
             SET pending_terminal_action = NULL, pending_terminal_reason = NULL,
                 termination_requested_at = NULL, updated_at = statement_timestamp()
             WHERE id = $1 AND status IN ('pending', 'running')
               AND terminal_id IS NOT DISTINCT FROM $2 AND started_at IS NOT DISTINCT FROM $3
               AND child_session_id IS NOT DISTINCT FROM $4 AND termination_requested_at = $5
               AND pending_terminal_action = $6 AND pending_terminal_reason IS NOT DISTINCT FROM $7",
                    &[
                        &intent.run_id,
                        &admitted.terminal_id,
                        &admitted.started_at,
                        &admitted.child_session.flatten(),
                        &admitted.requested_at.flatten(),
                        &intent.action.as_str(),
                        &intent.reason,
                    ],
                )
                .await?;
            Ok(changed == 1)
        })
        .await
        .map_err(StopFailure::Storage)?;
    if !cleared {
        return Err(StopFailure::CaptureConflict);
    }
    Ok(())
}

/// Holds the run and its terminal, checks them against the admitted row, decides the
/// caller's authority while they are held, and records the intent. Nothing is written
/// before the intent. A run on another machine, or one only its process can stop, records
/// none.
async fn lock(
    tx: &Transaction<'_>,
    execution: Execution<'_>,
    caller: Option<Uuid>,
    user: CallerUser,
    run: &AgentRunRow,
    request: Request<'_>,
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
                    machine_id, terminal_reason, resume_metadata_json, tool_calls_count, turns_used,
                    provider, pid, termination_requested_at, pending_terminal_action,
                    (SELECT terminal_context FROM sessions
                     WHERE sessions.id = agent_runs.child_session_id) AS terminal_context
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
    if !remote::owns_machine(tx, run.machine_id, user).await? {
        return Ok(Locked::Refused(Refusal::MachineNotOwned));
    }
    let counters = [
        row.get::<_, Option<i32>>("tool_calls_count")
            .unwrap_or_default(),
        row.get::<_, Option<i32>>("turns_used").unwrap_or_default(),
    ];
    let status = status_from_stored(row.get("status"))?;
    let startup = request.provider.and_then(|provider| provider.startup);
    // This stays ahead of the finished and parked paths, so the watchdog never asks for the
    // reap of a parked run, which is cancelled.
    if request.idle_reason.is_some() {
        let expected_status = if startup.is_some() {
            RunStatus::Pending
        } else {
            RunStatus::Running
        };
        if status != expected_status {
            return Ok(Locked::Refused(Refusal::NotActive { status }));
        }
        if row
            .get::<_, Option<SystemTime>>("termination_requested_at")
            .is_some()
            || row
                .get::<_, Option<&str>>("pending_terminal_action")
                .is_some()
        {
            return Ok(Locked::Conflict);
        }
    }
    let active = matches!(status, RunStatus::Pending | RunStatus::Running);
    if !active && !request.kill {
        return Ok(Locked::Refused(Refusal::NotActive { status }));
    }
    let parked = parked(
        status,
        row.get("terminal_reason"),
        row.get("resume_metadata_json"),
    );
    if run.machine_id != execution.machine_id {
        if terminal_id.is_none() {
            return Ok(Locked::Refused(Refusal::NoTerminal));
        }
        let Some(terminal) = terminal.filter(|terminal| {
            terminal.machine_id == run.machine_id && terminal.agent_run_id == Some(run.id)
        }) else {
            return Ok(Locked::Conflict);
        };
        if !active && terminal.state == State::Exited {
            return Ok(Locked::Finished { status, parked });
        }
        let Some(signal) = remote::node_signal(request.signal) else {
            return Ok(Locked::Refused(Refusal::UnsupportedSignal));
        };
        return Ok(Locked::Remote(Remote {
            signal,
            terminal: TerminalIncarnation::from(&terminal),
            parked,
            open: (active && !request.stop).then_some(status),
            counters,
        }));
    }
    if terminal.as_ref().is_some_and(|terminal| {
        terminal.machine_id != execution.machine_id
            || terminal.agent_run_id != Some(run.id)
            || startup.is_some_and(|startup| {
                TerminalIncarnation::from(terminal) != *startup
                    || terminal.session_id != child
                    || !matches!(terminal.state, State::Live | State::Pending)
            })
    }) {
        return Ok(Locked::Conflict);
    }
    let by_process = || {
        let context: Option<Value> = row.get("terminal_context");
        Locked::Process(Box::new(process::Target {
            admitted: Admitted {
                terminal_id,
                started_at,
                child_session: Some(child),
                requested_at: Some(row.get("termination_requested_at")),
                terminal_attempt: None,
            },
            status,
            parked,
            counters,
            provider: row.get("provider"),
            session: child,
            pid: row.get("pid"),
            session_pid: process::session_pid(context.as_ref()),
        }))
    };
    let (incarnation, exited) = match (terminal_id, terminal) {
        _ if !request.close_terminal => return Ok(by_process()),
        (Some(_), Some(terminal)) => {
            let exited = match terminal.state {
                State::Exited => true,
                State::Pending | State::Live => false,
                State::Orphaned => return Ok(by_process()),
            };
            (Some(TerminalIncarnation::from(&terminal)), exited)
        }
        (None, None) if request.idle_reason.is_some() && startup.is_none() => (None, false),
        _ => return Ok(by_process()),
    };
    if !active {
        return Ok(if exited || incarnation.is_none() {
            Locked::Finished { status, parked }
        } else {
            by_process()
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
            terminal_attempt: None,
        },
        incarnation,
        exited,
        counters,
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

/// Hands out the ending of a run that a kill found finished. A parked run's reap does that.
async fn settle(
    execution: Execution<'_>,
    run_id: Uuid,
    request: Request<'_>,
    parked: bool,
) -> Result<(), StopFailure> {
    if parked {
        return request_reap(execution, run_id).await;
    }
    deliver(execution, run_id, request).await;
    Ok(())
}

/// Ends the recovery window of a parked run. A run that recovery took over meanwhile is a
/// [`StopFailure::CaptureConflict`].
async fn request_reap(execution: Execution<'_>, run_id: Uuid) -> Result<(), StopFailure> {
    match reap::request(execution.pool, run_id).await {
        Ok(true) => Ok(()),
        Err(RelaunchError::Read(error)) => Err(StopFailure::Storage(error)),
        Ok(false) | Err(_) => Err(StopFailure::CaptureConflict),
    }
}

/// Hands the stored ending to the run's waiters. A refusal, as while the daemon stops,
/// leaves the stored ending for them to read.
async fn deliver(execution: Execution<'_>, run_id: Uuid, request: Request<'_>) {
    let message =
        (request.action == TerminalAction::Fail).then(|| format!("Agent {run_id} failed"));
    let handoff = CompletionHandoff::Existing { run_id, message };
    let _refused = execution.delivery.deliver_completion(handoff).await;
}
