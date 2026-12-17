//! Dormant routing for a launch attempt admitted by its durable owner.

use tokio::time::Instant;
use uuid::Uuid;

use super::{HubLaunchReply, HubLaunchRequest};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOpClient;
use crate::node_commands::SpawnPayload;
use crate::nodes::registry::Registry;

#[derive(Debug, PartialEq, Eq)]
pub struct LaunchIdentity {
    pub attempt_id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub run_id: Uuid,
    pub child_session_id: Uuid,
    pub parent_session_id: Uuid,
    pub terminal_id: Option<Uuid>,
}

pub struct AdmittedLaunch<'a> {
    pub identity: LaunchIdentity,
    pub route: LaunchRoute<'a>,
}

pub enum LaunchRoute<'a> {
    Hub(HubLaunchRequest<'a>),
    Node(Box<SpawnPayload>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchOutcome {
    HubReply(Box<HubLaunchReply>),
    NodeAccepted,
    NotDispatched,
    InDoubt,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LaunchReceipt {
    pub identity: LaunchIdentity,
    pub outcome: LaunchOutcome,
}

pub async fn dispatch_launch<C: WorkerChannel + Send + 'static>(
    _worker: &WorkerOpClient<C>,
    _nodes: &Registry,
    _hub_machine: Uuid,
    launch: AdmittedLaunch<'_>,
    _deadline: Instant,
) -> LaunchReceipt {
    LaunchReceipt {
        identity: launch.identity,
        outcome: LaunchOutcome::NotDispatched,
    }
}

#[cfg(test)]
mod tests;
