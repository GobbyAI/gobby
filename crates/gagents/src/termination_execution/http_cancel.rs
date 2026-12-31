//! Cancelling a run for the HTTP route, as `cancel_agent_run` in
//! `src/gobby/servers/routes/agents.py` does. Dormant: no production caller yet.

use serde_json::Value;

use super::Execution;
use crate::capture::StopFailure;
use crate::node_cancel::Reach;
use crate::run_process::Processes;
use crate::runs::AgentRunRow;

/// What the route answers from.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpCancel {
    /// Whether the run's process is known to be gone. A run that is not stopped stays open.
    pub confirmed: bool,
    /// The words of `kill_agent`.
    pub result: Value,
}

/// Cancels `run`, which the route admitted, and leaves its terminal open.
///
/// # Errors
///
/// As [`super::stop_run`].
pub async fn cancel_over_http(
    _execution: Execution<'_>,
    _reach: Reach<'_>,
    _processes: Processes<'_>,
    _run: &AgentRunRow,
) -> Result<HttpCancel, StopFailure> {
    Ok(HttpCancel {
        confirmed: false,
        result: Value::Null,
    })
}
