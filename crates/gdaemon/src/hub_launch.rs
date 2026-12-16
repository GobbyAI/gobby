//! Dormant hub-local launch boundary for the D110 worker operation.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOpClient;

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

#[derive(Debug, PartialEq, Eq)]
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
    NotDispatched,
    InDoubt,
}

pub async fn launch_on_hub<C: WorkerChannel + Send + 'static>(
    _worker: &WorkerOpClient<C>,
    _request: HubLaunchRequest<'_>,
    _deadline: Instant,
) -> Result<HubLaunchReply, HubLaunchError> {
    Err(HubLaunchError::NotDispatched)
}

#[cfg(test)]
#[path = "hub_launch/tests.rs"]
mod tests;
