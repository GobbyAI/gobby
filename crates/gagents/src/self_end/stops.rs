//! Stopping a run that ends itself where this machine's terminal host cannot stop it.

use gobby_core::postgres_pool::Transaction;
use serde_json::{Value, json};
use uuid::Uuid;

use super::SelfEnd;
use crate::capture::{
    EndedRun, RunTermination, StopEffect, StopFailure, StoppedTerminal, StoredEnding,
    TerminalIncarnation, end_admitted_run_in,
};
use crate::node_cancel::{NodeAnswer, NodeSignal, NodeStop};
use crate::run_process::Processes;
use crate::runs::completion::ComposedResult;
use crate::runs::{AgentRunRow, RunReadError, RunStatus};
use crate::termination::Admitted;
use crate::termination_execution::process::{self, Target};
use crate::termination_execution::{Refusal, remote};
use crate::termination_requests::KillSignal;

/// Has the node of `machine_id` stop the run and close its terminal `bound`: SIGTERM, then
/// SIGKILL once when the run outlives the grace. No user is checked, as in Python, so only the
/// run's own call may come here. An error leaves the run as it is.
pub(super) async fn through_node(
    execution: &SelfEnd,
    run_id: Uuid,
    machine_id: Uuid,
    bound: &TerminalIncarnation,
) -> Result<StopEffect, StopFailure> {
    let stop = |signal| NodeStop {
        machine_id,
        run_id,
        terminal_id: bound.terminal_id,
        signal,
        close_terminal: true,
    };
    let (nodes, grace) = (execution.stops.nodes.as_ref(), execution.stops.grace);
    let mut answer = nodes.cancel(stop(NodeSignal::Term)).await;
    if answer == NodeAnswer::StillRunning {
        tokio::time::sleep(grace).await;
        let kept = execution
            .pool
            .transaction(None, async |tx| {
                remote::still_bound(tx, run_id, bound).await
            })
            .await
            .map_err(StopFailure::Ending)?;
        if !kept {
            return Err(StopFailure::CaptureConflict);
        }
        answer = nodes.cancel(stop(NodeSignal::Kill)).await;
    }
    remote::proven(answer, machine_id).map_err(|_| StopFailure::Stop(None))
}

/// Ends the run its node stopped and closes its terminal in one transaction. A run or terminal
/// that is no longer the one stopped keeps its state.
pub(super) async fn end_stopped_by_node(
    execution: &SelfEnd,
    ending: &RunTermination<'_>,
    stopped: &StoppedTerminal,
    composed: &ComposedResult,
    admitted: &Admitted,
    bound: &TerminalIncarnation,
) -> Result<(EndedRun, StoredEnding), StopFailure> {
    let sessions = execution.sessions.clone();
    execution
        .pool
        .fenced_transaction(None, async |tx| {
            if !remote::still_bound(tx, ending.intent.run_id, bound).await? {
                return Ok(None);
            }
            let ended = end_admitted_run_in(
                tx,
                sessions,
                ending,
                stopped,
                Some(composed),
                Some(admitted),
            )
            .await?;
            let active = ended.as_ref().is_none_or(|(run, _)| {
                matches!(run.status, RunStatus::Pending | RunStatus::Running)
            });
            if !active && !execution.held_terminals.contains(&bound.terminal_id) {
                remote::close_terminal_in(tx, bound.terminal_id).await?;
            }
            Ok::<_, RunReadError>(ended)
        })
        .await
        .map_err(StopFailure::Ending)?
        .ok_or(StopFailure::CaptureConflict)
}

/// The command that signals the run's process through its node and leaves its terminal open,
/// or why it is not sent. As in Python the user must own the machine here, also for the run's
/// own call.
pub(super) async fn node_signal(
    tx: &Transaction<'_>,
    execution: &SelfEnd,
    run: &AgentRunRow,
    terminal_id: Option<Uuid>,
    signal: KillSignal,
) -> Result<Result<NodeStop, Refusal>, RunReadError> {
    if !remote::owns_machine(tx, run.machine_id, execution.stops.user).await? {
        return Ok(Err(Refusal::MachineNotOwned));
    }
    let Some(terminal_id) = terminal_id else {
        return Ok(Err(Refusal::NoTerminal));
    };
    let Some(signal) = remote::node_signal(signal) else {
        return Ok(Err(Refusal::UnsupportedSignal));
    };
    Ok(Ok(NodeStop {
        machine_id: run.machine_id,
        run_id: run.id,
        terminal_id,
        signal,
        close_terminal: false,
    }))
}

/// Sends the command and answers in the words of `kill_agent`.
pub(super) async fn signal_through_node(
    execution: &SelfEnd,
    run_id: Uuid,
    command: Result<NodeStop, Refusal>,
) -> Value {
    let sent = match command {
        Ok(stop) => {
            let answer = execution.stops.nodes.cancel(stop).await;
            remote::proven(answer, stop.machine_id).map(|_| stop.machine_id)
        }
        Err(refusal) => Err(refusal),
    };
    match sent {
        Ok(machine_id) => remote::stopped_by_node(run_id, machine_id),
        Err(refusal) => cleanup_error(refusal, run_id),
    }
}

/// Signals the run's process on this machine and answers in the words of `kill_agent`.
pub(super) async fn signal_process(
    execution: &SelfEnd,
    run_id: Uuid,
    target: &Target,
    signal: KillSignal,
) -> Value {
    let processes = Processes {
        table: execution.stops.processes.as_ref(),
        grace: execution.stops.grace,
    };
    match process::stop(processes, target, signal, false).await {
        Ok(process) => process.answer(),
        Err(refusal) => cleanup_error(refusal, run_id),
    }
}

/// A process that could not be stopped does not keep its run from succeeding.
fn cleanup_error(refusal: Refusal, run_id: Uuid) -> Value {
    json!({"terminal_cleanup_error": refusal.answer(run_id)["error"]})
}
