//! Sends `agent.cancel` to the node that runs a run, as `cancel` in
//! `src/gobby/hub/remote_cancel.py`. Dormant: no production caller yet.

use std::sync::Arc;

use gobby_agents::node_cancel::{NodeAnswer, NodeCancel, NodeStop};
use gobby_core::route_family::BoxFut;

use super::HubNodes;

/// The nodes connected to this hub. `None` answers every stop as an offline node.
pub struct ConnectedNodes(pub Option<Arc<HubNodes>>);

impl NodeCancel for ConnectedNodes {
    fn cancel(&self, _stop: NodeStop) -> BoxFut<'_, NodeAnswer> {
        Box::pin(async { NodeAnswer::Failed("not_ported".into()) })
    }
}

#[cfg(test)]
mod tests;
