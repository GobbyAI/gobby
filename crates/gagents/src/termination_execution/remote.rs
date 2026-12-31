//! Stopping a run on another machine through its node, as `cancel_remote_run` in
//! `src/gobby/hub/remote_cancel.py` does.
//!
//! No intent is stored before the node is asked: a node's exit event adopts a pending
//! intent, so a stop that failed would turn a later ordinary exit into a cancelled run.

use gobby_core::postgres_pool::Transaction;
use gobby_terminals::repository::{exit_run_terminal_in, get_for_update, mark_exited_in};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Execution, Refusal};
use crate::capture::{
    EndedRun, RunTermination, StopEffect, StopFailure, StoppedTerminal, TerminalIncarnation,
    end_admitted_run_in,
};
use crate::node_cancel::{CallerUser, NodeAnswer, NodeCancel, NodeSignal, NodeStop};
use crate::runs::{RunReadError, RunStatus};
use crate::termination_requests::KillSignal;

/// The answer of a node that runs nothing for the run, which Python counts as stopped.
const NOT_FOUND: &str = "not_found";

/// The signal a node accepts for `signal`, if it accepts it.
pub(crate) const fn node_signal(signal: KillSignal) -> Option<NodeSignal> {
    match signal {
        KillSignal::Term => Some(NodeSignal::Term),
        KillSignal::Kill => Some(NodeSignal::Kill),
        KillSignal::Int | KillSignal::Hup | KillSignal::Quit => None,
    }
}

pub(crate) async fn owns_machine(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    user: CallerUser,
) -> Result<bool, RunReadError> {
    let user = match user {
        CallerUser::Unbound => return Ok(true),
        CallerUser::Bound(None) => return Ok(false),
        CallerUser::Bound(Some(user)) => user,
    };
    let owner = tx
        .query_opt(
            "SELECT owner_user_id FROM machines WHERE id = $1",
            &[&machine_id],
        )
        .await?;
    Ok(owner.is_some_and(|row| row.get::<_, Uuid>(0) == user))
}

/// How the terminal came to be gone when `answer` proves it is.
pub(crate) fn proven(answer: NodeAnswer, machine_id: Uuid) -> Result<StopEffect, Refusal> {
    match answer {
        NodeAnswer::Stopped => Ok(StopEffect::Killed),
        NodeAnswer::Failed(code) if code == NOT_FOUND => Ok(StopEffect::AlreadyAbsent),
        NodeAnswer::StillRunning => Err(Refusal::NotStopped { machine_id }),
        NodeAnswer::Unreadable => Err(Refusal::ReplyLost { machine_id }),
        NodeAnswer::Failed(code) => Err(Refusal::NodeFailed { code }),
    }
}

/// The words of `kill_agent` for a run its node stopped.
pub(crate) fn stopped_by_node(run_id: Uuid, machine_id: Uuid) -> Value {
    json!({
        "success": true,
        "method": "node_command",
        "message": format!("Stopped run {run_id} on machine {machine_id}"),
    })
}

/// Sends `stop` once, with no transaction open, and ends the run only when the node proves
/// it stopped and its terminal is still the attempt `bound` names. A run that another writer
/// ended meanwhile keeps its ending. `open` is the status of a run that stays open: only its
/// terminal is settled.
pub(super) async fn stop(
    execution: Execution<'_>,
    nodes: &dyn NodeCancel,
    stop: NodeStop,
    bound: &TerminalIncarnation,
    open: Option<RunStatus>,
    ending: &RunTermination<'_>,
) -> super::Executed {
    let effect = match proven(nodes.cancel(stop).await, stop.machine_id) {
        Ok(effect) => effect,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let stopped = StoppedTerminal {
        effect,
        captured: None,
    };
    let sessions = execution.sessions.clone();
    let ended = execution
        .pool
        .fenced_transaction(None, async |tx| {
            if !still_bound(tx, stop.run_id, bound).await? {
                return Ok(None);
            }
            let ended = match open {
                Some(status) => Some(EndedRun {
                    status,
                    ended_here: false,
                    effect,
                }),
                None => end_admitted_run_in(tx, sessions, ending, &stopped, None, None)
                    .await?
                    .map(|(ended, _)| ended),
            };
            if stop.close_terminal && !execution.held_terminals.contains(&bound.terminal_id) {
                close_terminal_in(tx, bound.terminal_id).await?;
            }
            Ok::<Option<EndedRun>, RunReadError>(ended)
        })
        .await
        .map_err(StopFailure::Ending)?;
    ended.map(Ok).ok_or(StopFailure::CaptureConflict)
}

/// Marks a terminal its node closed as exited, whatever state its row is in.
pub(crate) async fn close_terminal_in(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
) -> Result<(), RunReadError> {
    exit_run_terminal_in(tx, terminal_id, &[]).await?;
    mark_exited_in(tx, terminal_id).await?;
    Ok(())
}

/// Locks the run and its terminal. False once the run is gone or its terminal is another
/// attempt.
pub(crate) async fn still_bound(
    tx: &Transaction<'_>,
    run_id: Uuid,
    bound: &TerminalIncarnation,
) -> Result<bool, RunReadError> {
    let run = tx
        .query_opt(
            "SELECT terminal_id FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run_id],
        )
        .await?;
    if run.and_then(|row| row.get::<_, Option<Uuid>>(0)) != Some(bound.terminal_id) {
        return Ok(false);
    }
    let terminal = get_for_update(tx, bound.terminal_id).await?;
    Ok(terminal.is_some_and(|terminal| TerminalIncarnation::from(&terminal) == *bound))
}
