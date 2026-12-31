//! Stopping a run through its own process, as `kill_agent` in `src/gobby/agents/kill.py` does
//! when no terminal host can. No transaction is open here, and nothing is stored.

use std::time::Duration;

use serde_json::Value;
use uuid::Uuid;

use super::Refusal;
use crate::run_process::{FoundVia, ProcessStop, Processes, SignalOutcome};
use crate::runs::RunStatus;
use crate::termination::Admitted;
use crate::termination_requests::KillSignal;
use crate::unhealthy::process::{AgentProcess, ProcessIdentity};

const POLL: Duration = Duration::from_millis(100);
/// How long a process that got SIGKILL may take to disappear, within the SIGTERM grace.
const KILL_WAIT: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(1)];

/// What the run lock read about the run's process.
pub(crate) struct Target {
    pub admitted: Admitted,
    /// The run's status while it was locked.
    pub status: RunStatus,
    /// A daemon stop parked the run.
    pub parked: bool,
    pub counters: [i32; 2],
    pub provider: String,
    pub session: Option<Uuid>,
    /// The pid the run recorded.
    pub pid: Option<i32>,
    /// The pid its session's terminal context names.
    pub session_pid: Option<i32>,
}

/// The `parent_pid` of a session's terminal context: a number, or a string holding one.
pub(crate) fn session_pid(context: Option<&Value>) -> Option<i32> {
    let pid = match context?.get("parent_pid")? {
        Value::Number(number) => i32::try_from(number.as_i64()?).ok()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (pid != 0).then_some(pid)
}

/// A process proven to be the run's.
struct Proven<'a> {
    process: AgentProcess<'a>,
    started: f64,
    found_via: FoundVia,
}

/// Signals the run's process, and with `close_terminal` also ends a proven process of its
/// session, by SIGTERM unless SIGKILL was asked. A process that outlives SIGTERM is killed.
/// `Err` when a proven process may still be there, or the one found is not provably the run's.
pub(crate) async fn stop(
    processes: Processes<'_>,
    target: &Target,
    signal: KillSignal,
    close_terminal: bool,
) -> Result<ProcessStop, Refusal> {
    let table = processes.table;
    let named = |pid| AgentProcess {
        pid,
        provider: &target.provider,
        session: target.session,
    };
    let Some((pid, found_via)) = find(processes, target) else {
        return Ok(ProcessStop::NoTarget);
    };
    let mut answer = ProcessStop::AlreadyDead { pid };
    // Kept until the session's process is stopped, so the agent does not live on.
    let mut refused = None;
    let mut proven = Vec::new();
    match table.inspect(&named(pid)) {
        ProcessIdentity::Matched { started } => proven.push(Proven {
            process: named(pid),
            started,
            found_via,
        }),
        ProcessIdentity::Exited => {}
        ProcessIdentity::Mismatched | ProcessIdentity::Unverifiable => {
            refused = Some(mismatch(pid, found_via, false));
        }
    }
    if close_terminal
        && let Some(other) = target.session_pid.filter(|other| *other != pid)
        && let ProcessIdentity::Matched { started } = table.inspect(&named(other))
    {
        proven.push(Proven {
            process: named(other),
            started,
            found_via: FoundVia::TerminalContext,
        });
    }

    // Read before the first signal, which can end a group.
    let groups: Vec<Option<i32>> = proven
        .iter()
        .map(|own| table.group(own.process.pid))
        .collect();
    let session = proven
        .iter()
        .position(|own| close_terminal && Some(own.process.pid) == target.session_pid);
    let mut signalled = Vec::new();
    let mut ending = Vec::new();
    for (index, own) in proven.into_iter().enumerate() {
        let pid = own.process.pid;
        let group = groups[index];
        let holds_session =
            session.is_some_and(|at| at == index || group.is_some() && groups[at] == group);
        let sending = match signal {
            KillSignal::Hup | KillSignal::Int | KillSignal::Quit if holds_session => {
                KillSignal::Term
            }
            asked => asked,
        };
        if group.is_none() || !signalled.contains(&group) {
            match table.signal_group(&own.process, own.started, sending) {
                SignalOutcome::Sent => {
                    signalled.push(group);
                    if !matches!(answer, ProcessStop::Signalled { .. }) {
                        answer = ProcessStop::Signalled {
                            pid,
                            signal,
                            found_via: own.found_via,
                        };
                    }
                }
                SignalOutcome::Gone if index == 0 => answer = ProcessStop::DiedDuringSignal,
                SignalOutcome::Unproven if index == 0 => {
                    refused.get_or_insert(mismatch(pid, own.found_via, false));
                    continue;
                }
                SignalOutcome::Denied => return Err(Refusal::ProcessDenied { pid }),
                SignalOutcome::Gone | SignalOutcome::Unproven => {}
            }
        }
        if sending == KillSignal::Term {
            ending.push(own);
        }
    }
    let ended = kill_survivors(processes, ending).await;
    match refused {
        Some(refusal) => Err(refusal),
        None => ended.map(|()| answer),
    }
}

/// The run's pid: the one it recorded, the one its session's terminal context names, or a
/// process whose arguments name the session. Of several such, the highest proven one.
fn find(processes: Processes<'_>, target: &Target) -> Option<(i32, FoundVia)> {
    if let Some(pid) = target.pid.filter(|pid| *pid != 0) {
        return Some((pid, FoundVia::Run));
    }
    if let Some(pid) = target.session_pid {
        return Some((pid, FoundVia::TerminalContext));
    }
    let session = target.session?;
    let naming = processes.table.naming(session);
    if let [pid] = naming[..] {
        return Some((pid, FoundVia::Search));
    }
    naming
        .into_iter()
        .filter(|pid| {
            let process = AgentProcess {
                pid: *pid,
                provider: &target.provider,
                session: Some(session),
            };
            matches!(
                processes.table.inspect(&process),
                ProcessIdentity::Matched { .. }
            )
        })
        .max()
        .map(|pid| (pid, FoundVia::SearchOfSeveral))
}

/// Waits out the grace, then kills each process that is still there and still the run's.
async fn kill_survivors(
    processes: Processes<'_>,
    mut proven: Vec<Proven<'_>>,
) -> Result<(), Refusal> {
    let table = processes.table;
    wait(processes, &mut proven, processes.grace).await;
    for own in &proven {
        let pid = own.process.pid;
        match table.inspect(&own.process) {
            ProcessIdentity::Matched { started } if started == own.started => {}
            ProcessIdentity::Exited => continue,
            _ => return Err(mismatch(pid, own.found_via, true)),
        }
        match table.signal_group(&own.process, own.started, KillSignal::Kill) {
            SignalOutcome::Sent | SignalOutcome::Gone => {}
            SignalOutcome::Unproven => return Err(mismatch(pid, own.found_via, true)),
            SignalOutcome::Denied => return Err(Refusal::ProcessDenied { pid }),
        }
    }
    let [least, most] = KILL_WAIT;
    wait(processes, &mut proven, processes.grace.clamp(least, most)).await;
    match proven.first() {
        Some(own) => Err(Refusal::ProcessAlive {
            pid: own.process.pid,
            found_via: own.found_via,
        }),
        None => Ok(()),
    }
}

/// Leaves the processes that are still running after `limit`.
async fn wait(processes: Processes<'_>, proven: &mut Vec<Proven<'_>>, limit: Duration) {
    let until = tokio::time::Instant::now() + limit;
    loop {
        proven.retain(|own| processes.table.running(own.process.pid, own.started));
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if proven.is_empty() || left.is_zero() {
            return;
        }
        tokio::time::sleep(POLL.min(left)).await;
    }
}

const fn mismatch(pid: i32, found_via: FoundVia, after_term: bool) -> Refusal {
    Refusal::ProcessMismatch {
        pid,
        found_via,
        after_term,
    }
}
