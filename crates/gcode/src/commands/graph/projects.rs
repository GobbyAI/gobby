//! `gcode graph projects`: every project namespace the code-index graph holds, so the daemon can
//! find namespaces its hub no longer knows and purge them.

use std::collections::BTreeSet;

use anyhow::Context as _;
use gobby_core::falkor::GraphClient;
use serde_json::{Value, json};

use crate::config::Context;
use crate::graph::code_graph;
use crate::graph::typed_query::TypedQuery;
use crate::output::{self, Format};

/// One read per code-index node label (the namespace clear's own list), each returning the
/// distinct `project` values on it, so a namespace that survives only as one kind of node is
/// still listed. Label-anchored, so nodes other graphs keep in the same store are never listed.
pub(crate) fn graph_project_ids_queries() -> Vec<TypedQuery> {
    code_graph::NODE_LABELS
        .iter()
        .map(|label| {
            TypedQuery::new(format!(
                "MATCH (n:{label}) WHERE n.project IS NOT NULL RETURN DISTINCT n.project AS project"
            ))
        })
        .collect()
}

/// The distinct project ids of every code-index node in the graph `client` names, sorted.
pub(crate) fn read_graph_project_ids(client: &mut GraphClient) -> anyhow::Result<Vec<String>> {
    let mut project_ids = BTreeSet::new();
    for query in graph_project_ids_queries() {
        for row in client.query(&query.cypher, Some(query.params))? {
            let project = row
                .get("project")
                .and_then(Value::as_str)
                .context("graph projects row is missing its project value")?;
            project_ids.insert(project.to_owned());
        }
    }
    Ok(project_ids.into_iter().collect())
}

/// [`read_graph_project_ids`], or none when the store holds no such graph. A query alone would
/// create the absent graph.
pub(crate) fn read_existing_graph_project_ids(
    client: &mut GraphClient,
) -> anyhow::Result<Vec<String>> {
    if client.graph_exists()? {
        read_graph_project_ids(client)
    } else {
        Ok(Vec::new())
    }
}

/// Print every project namespace in the configured code-index graph.
pub(crate) fn run(ctx: &Context, format: Format) -> anyhow::Result<()> {
    code_graph::require_graph_reads(ctx)?;
    let project_ids = code_graph::with_required_core_graph(ctx, read_graph_project_ids)?;
    match format {
        Format::Json => output::print_json(&json!({ "project_ids": project_ids })),
        Format::Text => output::print_text(&project_ids.join("\n")),
    }
}

#[cfg(test)]
mod tests;
