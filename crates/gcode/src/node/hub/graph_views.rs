//! Graph payloads for a hub-selected checkout.

use gobby_core::config::FalkorConfig;

use crate::commands::scope::{ScopedPathInput, resolve_path_input};
use crate::config::{Context, FALKORDB_GRAPH_NAME};
use crate::graph::code_graph::{
    GraphBlastRadiusTarget, blast_radius_payload, file_payload, neighbors_payload, overview_payload,
};
use crate::node::{NodeScope, RouteError};

use super::{HubScope, route_error};

pub use crate::graph::code_graph::GraphPayload;

pub enum GraphView<'a> {
    Overview {
        limit: usize,
    },
    File(&'a str),
    Neighbors {
        symbol_id: &'a str,
        limit: usize,
    },
    BlastRadius {
        target: BlastTarget<'a>,
        depth: usize,
        limit: usize,
    },
}

pub enum BlastTarget<'a> {
    File(&'a str),
    Symbol(&'a str),
}

/// Reads the same payload as the CLI using only the supplied hub service configuration.
pub fn read(
    hub: &HubScope,
    scope: &NodeScope,
    falkor: Option<FalkorConfig>,
    view: GraphView<'_>,
) -> Result<GraphPayload, RouteError> {
    let mut ctx = hub.context(scope)?;
    ctx.falkordb = falkor.map(|config| crate::config::FalkorConfig {
        host: config.host,
        port: config.port,
        password: config.password,
        graph_name: FALKORDB_GRAPH_NAME.to_owned(),
    });
    let payload = match view {
        GraphView::Overview { limit } => overview_payload(&ctx, limit, true),
        GraphView::File(path) => file_payload(&ctx, &resolve_file(&ctx, path)?, true),
        GraphView::Neighbors { symbol_id, limit } => {
            neighbors_payload(&ctx, symbol_id, limit, true)
        }
        GraphView::BlastRadius {
            target,
            depth,
            limit,
        } => {
            let target = match target {
                BlastTarget::File(path) => {
                    GraphBlastRadiusTarget::FilePath(resolve_file(&ctx, path)?)
                }
                BlastTarget::Symbol(id) => GraphBlastRadiusTarget::SymbolId(id.to_owned()),
            };
            blast_radius_payload(&ctx, target, depth, limit, true)
        }
    };
    payload.map_err(|error| route_error("read_failed", error))
}

fn resolve_file(ctx: &Context, path: &str) -> Result<String, RouteError> {
    resolve_path_input(ctx, &ctx.project_root, ScopedPathInput::ExactFile(path))
        .map_err(|error| route_error("invalid_file_scope", error.into()))
}
