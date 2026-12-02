//! Graph payloads for a hub-selected checkout.

use gobby_core::config::FalkorConfig;

use crate::commands::graph::read_symbol_path;
use crate::commands::scope::{ScopedPathInput, resolve_path_input};
use crate::config::{Context, FALKORDB_GRAPH_NAME};
use crate::graph::code_graph::{
    GraphBlastRadiusTarget, blast_radius_graph, file_graph, project_overview_graph,
    symbol_neighbors,
};
use crate::node::{NodeScope, RouteError};
use crate::search::fts::resolve_graph_path_endpoint;

use super::{HubScope, route_error};

pub use crate::commands::graph::GraphPathResponse;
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
    let ctx = graph_context(hub, scope, falkor)?;
    let payload = match view {
        GraphView::Overview { limit } => project_overview_graph(&ctx, limit),
        GraphView::File(path) => file_graph(&ctx, &resolve_file(&ctx, path)?),
        GraphView::Neighbors { symbol_id, limit } => symbol_neighbors(&ctx, symbol_id, limit),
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
            blast_radius_graph(&ctx, target, depth, limit)
        }
    };
    payload.map_err(|error| route_error("read_failed", error))
}

/// Reads the directional CLI path response within the hub-selected project.
pub fn path(
    hub: &HubScope,
    scope: &NodeScope,
    falkor: Option<FalkorConfig>,
    symbol_a: &str,
    symbol_b: &str,
    max_depth: usize,
) -> Result<GraphPathResponse, RouteError> {
    let ctx = graph_context(hub, scope, falkor)?;
    let mut conn = gobby_core::postgres::connect_readonly(&ctx.database_url)
        .map_err(|error| route_error("database_unavailable", error))?;
    read_symbol_path(&ctx, symbol_a, symbol_b, max_depth, |input| {
        resolve_graph_path_endpoint(&mut conn, &ctx, input)
    })
    .map_err(|error| route_error("read_failed", error))
}

fn graph_context(
    hub: &HubScope,
    scope: &NodeScope,
    falkor: Option<FalkorConfig>,
) -> Result<Context, RouteError> {
    let mut ctx = hub.context(scope)?;
    ctx.falkordb = falkor.map(|config| crate::config::FalkorConfig {
        host: config.host,
        port: config.port,
        password: config.password,
        graph_name: FALKORDB_GRAPH_NAME.to_owned(),
    });
    Ok(ctx)
}

fn resolve_file(ctx: &Context, path: &str) -> Result<String, RouteError> {
    resolve_path_input(ctx, &ctx.project_root, ScopedPathInput::ExactFile(path))
        .map_err(|error| route_error("invalid_file_scope", error.into()))
}
