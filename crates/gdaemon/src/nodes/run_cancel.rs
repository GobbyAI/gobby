//! Sends `agent.cancel` to the node that runs a run, as `cancel` in
//! `src/gobby/hub/remote_cancel.py`. Dormant: no production caller yet.

use std::sync::Arc;

use gobby_agents::node_cancel::{NodeAnswer, NodeCancel, NodeSignal, NodeStop};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use super::{HubNodes, internal_api};
use crate::node_commands::{
    CONTRACT_VERSION, CancelCommand, CancelCommandName, CancelPayload, CancelSignal, CommandFrame,
    CommandTag, ReplyFrame, ReplyResult,
};

/// The nodes connected to this hub. `None` answers every stop as an offline node.
pub struct ConnectedNodes(pub Option<Arc<HubNodes>>);

impl NodeCancel for ConnectedNodes {
    fn cancel(&self, stop: NodeStop) -> BoxFut<'_, NodeAnswer> {
        Box::pin(async move {
            let id = Uuid::new_v4();
            let frame = CommandFrame::Cancel(CancelCommand {
                frame_type: CommandTag,
                v: CONTRACT_VERSION,
                request_id: id.to_string(),
                command: CancelCommandName,
                payload: CancelPayload {
                    run_id: stop.run_id.to_string(),
                    terminal_id: Some(stop.terminal_id.to_string()),
                    signal: match stop.signal {
                        NodeSignal::Term => CancelSignal::Term,
                        NodeSignal::Kill => CancelSignal::Kill,
                    },
                    close_terminal: Some(stop.close_terminal),
                },
            });
            let reply = internal_api::dispatch(
                self.0.as_deref(),
                stop.machine_id,
                id,
                frame,
                internal_api::DEFAULT_COMMAND_TIMEOUT_MS,
            )
            .await;
            match reply {
                ReplyFrame::Ok(reply) => match reply.result {
                    ReplyResult::Stopped(result) if result.stopped => NodeAnswer::Stopped,
                    ReplyResult::Stopped(_) => NodeAnswer::StillRunning,
                    _ => NodeAnswer::Unreadable,
                },
                ReplyFrame::Err(reply) => NodeAnswer::Failed(reply.error.code),
            }
        })
    }
}

#[cfg(test)]
mod tests;
