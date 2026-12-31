//! Cancelling a run for the HTTP route, as `cancel_agent_run` in
//! `src/gobby/servers/routes/agents.py` does. Dormant: no production caller yet.

use serde_json::{Value, json};

use super::{Execution, Request, execute};
use crate::capture::{StopEffect, StopFailure};
use crate::node_cancel::Reach;
use crate::run_process::Processes;
use crate::runs::{AgentRunRow, TerminalAction};
use crate::termination_requests::KillSignal;

/// What the route answers from.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpCancel {
    /// Whether the run's process is known to be gone. A run that is not stopped stays open.
    pub confirmed: bool,
    /// The words of `kill_agent`.
    pub result: Value,
}

/// Cancels `run`, which the route admitted, and leaves its terminal open. The route decides
/// who may call it, so no session is checked; `reach` names the user, who must own the run's
/// machine.
///
/// # Errors
///
/// As [`super::stop_run`]. Nothing is stored then, because the process may still be alive.
pub async fn cancel_over_http(
    execution: Execution<'_>,
    reach: Reach<'_>,
    processes: Processes<'_>,
    run: &AgentRunRow,
) -> Result<HttpCancel, StopFailure> {
    let request = Request {
        action: TerminalAction::Cancel,
        signal: KillSignal::Term,
        close_terminal: false,
        kill: true,
        stop: true,
        idle_reason: None,
        provider: None,
    };
    let outcome = execute(
        execution,
        Some(reach),
        Some(processes),
        None,
        run,
        request,
        &mut async || true,
    )
    .await?;
    let (confirmed, result) = match outcome {
        Err(refusal) => (false, refusal.answer(run.id)),
        Ok(stopped) => {
            let result = match (stopped.process, stopped.ended.effect) {
                (Some(process), _) => process.answer(),
                (None, StopEffect::AlreadyAbsent) if !stopped.ended.ended_here => json!({
                    "success": true,
                    "message": format!("Agent run {} already ended", run.id),
                    "already_dead": true,
                }),
                (None, _) => json!({
                    "success": true,
                    "method": "node_command",
                    "message": format!("Stopped run {} on machine {}", run.id, run.machine_id),
                }),
            };
            (true, result)
        }
    };
    Ok(HttpCancel { confirmed, result })
}
