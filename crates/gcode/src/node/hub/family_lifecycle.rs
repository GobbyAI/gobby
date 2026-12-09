//! Graph lifecycle operations for a hub-selected checkout.

use gobby_core::config::FalkorConfig;
use serde_json::Value;

use crate::commands::graph::{clear_project_graph, rebuild_project_graph};
use crate::config::Context;
use crate::graph::code_graph::GraphLifecycleOutput;
use crate::index_lock;
use crate::node::{NodeScope, RouteError};

use super::{HubScope, graph_views::graph_context, route_error};

pub fn clear(
    hub: &HubScope,
    scope: &NodeScope,
    falkor: Option<FalkorConfig>,
) -> Result<Value, RouteError> {
    run(hub, scope, falkor, clear_project_graph)
}

pub fn rebuild(
    hub: &HubScope,
    scope: &NodeScope,
    falkor: Option<FalkorConfig>,
) -> Result<Value, RouteError> {
    run(hub, scope, falkor, rebuild_project_graph)
}

fn run(
    hub: &HubScope,
    scope: &NodeScope,
    falkor: Option<FalkorConfig>,
    operation: fn(&Context) -> anyhow::Result<GraphLifecycleOutput>,
) -> Result<Value, RouteError> {
    let ctx = graph_context(hub, scope, falkor)?;
    index_lock::with_exclusive_project_lock(&ctx, || operation(&ctx))
        .map(|output| output.payload)
        .map_err(|error| route_error("graph_lifecycle_failed", error))
}
