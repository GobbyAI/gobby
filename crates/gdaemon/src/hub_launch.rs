//! Dormant hub-local launch boundary for the D110 worker operation.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOpClient};

pub mod composition;
pub mod native;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant until placed launch activation")
)]
pub(crate) mod placed;

const LAUNCH_OP: &str = "agent_runtime_spawn";

/// Admitted launch facts, including the sandbox-wrapped command and replacement environment.
#[derive(Serialize)]
pub struct HubLaunchRequest<'a> {
    pub argv: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub project_id: &'a str,
    pub machine_id: &'a str,
    pub child_session_id: &'a str,
    pub parent_session_id: &'a str,
    pub agent_run_id: &'a str,
    pub title: Option<&'a str>,
    pub auth_cli: &'a str,
    pub cwd: &'a str,
    pub timeout_ms: NonZeroU32,
    pub retry_terminal_id: Option<&'a str>,
}

/// Worker `SpawnResult`, including ordinary refusals that finished with a reply.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct HubLaunchReply {
    pub success: bool,
    pub run_id: String,
    pub child_session_id: Option<String>,
    pub status: String,
    pub pid: Option<i64>,
    pub backend: Option<String>,
    pub error: Option<String>,
    pub error_detail: Option<String>,
    pub message: Option<String>,
    pub codex_session_id: Option<String>,
    pub terminal_id: Option<String>,
    pub locator: Option<Map<String, Value>>,
    pub retryable_infrastructure: bool,
    pub prior_attempt: Option<(i64, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HubLaunchError {
    /// The runtime operation could not have started.
    NotDispatched,
    /// The worker may have acted. Reconcile owned state before any further launch action.
    InDoubt,
}

/// Invoke the hub worker once. The caller owns durable run and placement state.
/// The exchange deadline is independent of the runtime timeout carried in the request.
pub async fn launch_on_hub<C: WorkerChannel + Send + 'static>(
    worker: &WorkerOpClient<C>,
    request: HubLaunchRequest<'_>,
    deadline: Instant,
) -> Result<HubLaunchReply, HubLaunchError> {
    if request.argv.first().is_none_or(String::is_empty) {
        return Err(HubLaunchError::NotDispatched);
    }
    let params = serde_json::to_value(&request).map_err(|_| HubLaunchError::NotDispatched)?;
    let reply = worker
        .invoke(LAUNCH_OP, params, deadline)
        .await
        .map_err(|error| match error {
            OpError::NotServing
            | OpError::UnknownCommand
            | OpError::Unwritten
            | OpError::Inadmissible => HubLaunchError::NotDispatched,
            // A channel error does not prove whether the request reached the worker.
            OpError::OpFailed(_) | OpError::Deadline | OpError::Channel => HubLaunchError::InDoubt,
        })?;
    if reply.get("_type").and_then(Value::as_str) != Some("SpawnResult") {
        return Err(HubLaunchError::InDoubt);
    }
    let reply: HubLaunchReply =
        serde_json::from_value(reply).map_err(|_| HubLaunchError::InDoubt)?;
    if reply.run_id != request.agent_run_id
        || reply.child_session_id.as_deref() != Some(request.child_session_id)
        || (reply.success && reply.terminal_id.as_deref().is_none_or(str::is_empty))
        || matches!(
            (request.retry_terminal_id, reply.terminal_id.as_deref()),
            (Some(expected), Some(actual)) if expected != actual
        )
    {
        return Err(HubLaunchError::InDoubt);
    }
    Ok(reply)
}

#[cfg(test)]
#[path = "hub_launch/tests.rs"]
mod tests;
