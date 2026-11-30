//! Deletes the graph versions of one path that no selector on any machine and no pin
//! references any more, and resets their `graph_synced` flag so a later selection of the
//! same content projects it again.

use std::collections::BTreeSet;

use postgres::GenericClient;

use crate::graph::code_graph::CodeGraph;

#[cfg(test)]
#[path = "retire/tests.rs"]
mod tests;

/// What one retirement of a path decides from the graph's versions and the references.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RetirePlan {
    /// Graph versions of the path that nothing references, in the order the graph gave them.
    pub(crate) retired_hashes: Vec<String>,
    /// True when no graph version of the path survives, so its bare file node goes too.
    pub(crate) delete_file_node: bool,
}

/// What one retirement of a path deleted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RetireReport {
    /// The content versions deleted from the graph.
    pub(crate) retired_hashes: Vec<String>,
    /// True when the path's bare file node was deleted.
    pub(crate) file_node_deleted: bool,
}

/// Decides which of `graph_hashes` to delete given the `referenced` content hashes.
pub(crate) fn plan_retirement(
    _graph_hashes: &[String],
    _referenced: &BTreeSet<String>,
) -> RetirePlan {
    RetirePlan::default()
}

/// Deletes from the graph every version of `path` in `project` that no selector on any
/// machine and no pin references, resetting each one's `graph_synced`. The caller holds the
/// exclusive lock for the path or the exclusive project lock, so no selector moves meanwhile.
pub(crate) fn retire_unreferenced_path_versions(
    _graph: &mut CodeGraph<'_>,
    _conn: &mut impl GenericClient,
    _project: &str,
    _path: &str,
) -> anyhow::Result<RetireReport> {
    Ok(RetireReport::default())
}
