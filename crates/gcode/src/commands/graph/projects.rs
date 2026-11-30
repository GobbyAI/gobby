//! `gcode graph projects`: every project namespace the code-index graph holds, so the daemon can
//! find namespaces its hub no longer knows and purge them.

use gobby_core::falkor::GraphClient;

use crate::graph::typed_query::TypedQuery;

/// One read per code-index node label, each returning the distinct `project` values on it.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the graph projects command is not wired yet")
)]
pub(crate) fn graph_project_ids_queries() -> Vec<TypedQuery> {
    Vec::new()
}

/// The distinct project ids of every code-index node in the graph `client` names, sorted.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the graph projects command is not wired yet")
)]
pub(crate) fn read_graph_project_ids(client: &mut GraphClient) -> anyhow::Result<Vec<String>> {
    let _ = client;
    Ok(Vec::new())
}

#[cfg(test)]
mod tests;
