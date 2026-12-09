//! Hub-scoped graph search for the code index HTTP family.

use crate::node::{NodeScope, RouteError};
use crate::search::fts::{search_graph_symbols_by_name, search_symbols_fts_visible};

use super::{HubScope, route_error};

/// The symbol fields used by the graph search response.
pub struct SymbolHit {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file_path: String,
    pub line_start: usize,
    pub signature: Option<String>,
}

/// Searches the hub selector before limiting, with the HTTP name fallback on no BM25 hits.
pub fn graph_search(
    hub: &HubScope,
    scope: &NodeScope,
    query: &str,
    limit: usize,
) -> Result<Vec<SymbolHit>, RouteError> {
    let ctx = hub.context(scope)?;
    // This route can serve name matches while the optional BM25 search is unavailable.
    let mut conn = gobby_core::postgres::connect_readonly(&ctx.database_url)
        .and_then(|mut conn| {
            conn.batch_execute("SET max_parallel_workers_per_gather = 0")?;
            Ok(conn)
        })
        .map_err(|error| route_error("database_unavailable", error))?;
    let fts = search_symbols_fts_visible(&mut conn, query, &ctx, None, None, &[], limit);
    let mut symbols = fts.unwrap_or_else(|_| {
        log::debug!("Code graph BM25 search unavailable; trying visible symbol names");
        Vec::new()
    });
    if symbols.is_empty() {
        symbols = search_graph_symbols_by_name(&mut conn, query, &ctx, limit)
            .map_err(|error| route_error("read_failed", error))?;
    }
    Ok(symbols
        .into_iter()
        .map(|symbol| SymbolHit {
            id: symbol.id,
            name: symbol.name,
            kind: symbol.kind,
            file_path: symbol.file_path,
            line_start: symbol.line_start,
            signature: symbol.signature,
        })
        .collect())
}
