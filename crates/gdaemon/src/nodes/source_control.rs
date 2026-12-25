//! Connect the source-control status port to the serving hub's live node channel.

use std::path::Path;
use std::time::Duration;

use gobby_source::{NodeStatus, RemoteGitStatus, StatusScope};
use uuid::Uuid;

use super::NativeRoutes;
use crate::front_door::FrontDoorState;
use crate::node_commands::{
    CONTRACT_VERSION, CheckoutStatusName, CommandFrame, CommandTag, ReplyFrame, ReplyResult,
    StatusCommand, StatusPayload,
};

impl NodeStatus for FrontDoorState {
    fn node_connected(&self, machine: Uuid) -> bool {
        matches!(&self.native, NativeRoutes::Hub(hub) if hub.registry.is_connected(machine))
    }

    async fn node_status(
        &self,
        scope: StatusScope,
        checkout: &Path,
        timeout: Duration,
    ) -> Option<RemoteGitStatus> {
        let NativeRoutes::Hub(hub) = &self.native else {
            return None;
        };
        let sender = hub.registry.command_sender(scope.machine_id)?;
        let id = Uuid::new_v4();
        let command = CommandFrame::Status(StatusCommand {
            frame_type: CommandTag,
            v: CONTRACT_VERSION,
            request_id: id.to_string(),
            command: CheckoutStatusName,
            payload: StatusPayload {
                project_id: scope.project_id?.to_string(),
                root_path: checkout.to_str()?.to_owned(),
            },
        });
        let ReplyFrame::Ok(reply) = tokio::time::timeout(timeout, sender.request(id, command))
            .await
            .ok()??
        else {
            return None;
        };
        if reply.v != CONTRACT_VERSION {
            return None;
        }
        let ReplyResult::Status(result) = reply.result else {
            return None;
        };
        Some(RemoteGitStatus {
            current_branch: result.current_branch,
            branch_count: result.branch_count,
            ahead: result.ahead.and_then(|value| i64::try_from(value).ok()),
            behind: result.behind.and_then(|value| i64::try_from(value).ok()),
        })
    }
}
