//! Complete an admitted removal already recorded in the node's pending state.

use std::sync::Arc;

use serde_json::json;

use super::{Dispatched, NodeAgents, Stage, reply_err, reply_ok, workspace};
use crate::node_commands::RemoveCommand;

pub(super) async fn run(agents: &Arc<NodeAgents>, command: RemoveCommand) -> Dispatched {
    let request_id = &command.request_id;
    let reply = match workspace::resume_stale_removal(agents, &command.payload).await {
        Some(Ok(())) => reply_ok(request_id, json!({"outcome": "removed"})),
        Some(Err(_)) => reply_err(
            request_id,
            "command_failed",
            "pending worktree removal could not finish",
            Stage::Partial,
        ),
        None => reply_err(
            request_id,
            "unknown_command",
            "unknown command",
            Stage::None,
        ),
    };
    Dispatched::answer(reply)
}
