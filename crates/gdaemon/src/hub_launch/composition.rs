//! Dormant routing for a launch attempt admitted by its durable owner.

use gobby_ai::llm::endpoint_prepare::lookup_reason;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::{HubLaunchError, HubLaunchReply, HubLaunchRequest, launch_on_hub};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOpClient;
use crate::node_commands::{
    CONTRACT_VERSION, CommandFrame, CommandTag, ReplyFrame, ReplyResult, SpawnCommand,
    SpawnCommandName, SpawnPayload, Stage,
};
use crate::nodes::registry::Registry;

const NO_LOOKUP: &str = "The agent's machine cannot look up its loaded model yet; update Gobby \
                         there or name the model";

/// Durable identity supplied by the owner before either transport can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchIdentity {
    pub attempt_id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub run_id: Uuid,
    pub child_session_id: Uuid,
    pub parent_session_id: Uuid,
    pub terminal_id: Option<Uuid>,
}

impl LaunchIdentity {
    pub(super) fn matches_payload(
        &self,
        project: &str,
        run: &str,
        child: &str,
        parent: Option<&str>,
        terminal: Option<&str>,
    ) -> bool {
        project == self.project_id.to_string()
            && run == self.run_id.to_string()
            && child == self.child_session_id.to_string()
            && parent == Some(self.parent_session_id.to_string().as_str())
            && terminal == self.terminal_id.map(|id| id.to_string()).as_deref()
    }
}

/// A prepared payload for one attempt admitted by the durable owner.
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
    /// The node acknowledged durable admission, with the model it looked up, if it had to. Process
    /// state arrives separately.
    NodeAccepted(Option<String>),
    /// The node started nothing, for the reason in this text for the caller.
    NodeRefused(String),
    /// The transport or destination proved this attempt could not start.
    NotDispatched,
    /// Preserve the attempt for reconciliation by its durable owner.
    InDoubt,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LaunchReceipt {
    pub identity: LaunchIdentity,
    pub outcome: LaunchOutcome,
}

/// Dispatch once to the admitted machine. The caller keeps the attempt pending
/// if this future is cancelled, and settles it only with durable evidence.
pub async fn dispatch_launch<C: WorkerChannel + Send + 'static>(
    worker: &WorkerOpClient<C>,
    nodes: &Registry,
    hub_machine: Uuid,
    launch: AdmittedLaunch<'_>,
    deadline: Instant,
) -> LaunchReceipt {
    let AdmittedLaunch { identity, route } = launch;
    let outcome = match route {
        LaunchRoute::Hub(request)
            if identity.machine_id == hub_machine
                && request.machine_id == hub_machine.to_string()
                && identity.matches_payload(
                    request.project_id,
                    request.agent_run_id,
                    request.child_session_id,
                    Some(request.parent_session_id),
                    request.retry_terminal_id,
                ) =>
        {
            match launch_on_hub(worker, request, deadline).await {
                Ok(reply) => LaunchOutcome::HubReply(Box::new(reply)),
                Err(HubLaunchError::NotDispatched) => LaunchOutcome::NotDispatched,
                Err(HubLaunchError::InDoubt) => LaunchOutcome::InDoubt,
            }
        }
        LaunchRoute::Node(payload)
            if identity.machine_id != hub_machine
                && identity.matches_payload(
                    &payload.project_id,
                    &payload.run_id,
                    &payload.session_id,
                    payload.parent_session_id.as_deref(),
                    Some(&payload.terminal_id),
                ) =>
        {
            launch_on_node(nodes, &identity, *payload, deadline).await
        }
        _ => LaunchOutcome::NotDispatched,
    };
    LaunchReceipt { identity, outcome }
}

async fn launch_on_node(
    nodes: &Registry,
    identity: &LaunchIdentity,
    payload: SpawnPayload,
    deadline: Instant,
) -> LaunchOutcome {
    let Some(sender) = nodes.command_sender(identity.machine_id) else {
        return LaunchOutcome::NotDispatched;
    };
    let request_id = identity.attempt_id.to_string();
    let looked_up = payload.model_lookup.is_some();
    let command = CommandFrame::Spawn(Box::new(SpawnCommand {
        frame_type: CommandTag,
        v: CONTRACT_VERSION,
        request_id: request_id.clone(),
        command: SpawnCommandName,
        payload,
    }));
    if Instant::now() >= deadline {
        return LaunchOutcome::NotDispatched;
    }
    match timeout_at(deadline, sender.request(identity.attempt_id, command)).await {
        Ok(Some(ReplyFrame::Ok(reply)))
            if reply.v == CONTRACT_VERSION && reply.request_id == request_id =>
        {
            match reply.result {
                ReplyResult::Accepted(accepted) => {
                    LaunchOutcome::NodeAccepted(accepted.model.filter(|_| looked_up))
                }
                _ => LaunchOutcome::InDoubt,
            }
        }
        // A generic command failure can follow a failed sync of the renamed
        // acceptance snapshot, leaving the durable state uncertain.
        Ok(Some(ReplyFrame::Err(reply)))
            if reply.v == CONTRACT_VERSION
                && reply.request_id == request_id
                && reply.error.stage == Some(Stage::None) =>
        {
            let message = &reply.error.message;
            match reply.error.code.as_str() {
                "model_unavailable" if looked_up => {
                    let reason = lookup_reason(message);
                    LaunchOutcome::NodeRefused(format!("The agent's machine: {reason}"))
                }
                // An older node names the field that it does not know.
                "invalid_payload" if looked_up && message.contains("model_lookup") => {
                    LaunchOutcome::NodeRefused(NO_LOOKUP.to_owned())
                }
                "invalid_payload" | "invalid_write_grant" | "cancelled" => {
                    LaunchOutcome::NotDispatched
                }
                _ => LaunchOutcome::InDoubt,
            }
        }
        _ => LaunchOutcome::InDoubt,
    }
}

#[cfg(test)]
mod tests;
