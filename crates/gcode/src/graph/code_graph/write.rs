//! Code-index graph projection writes.
//!
//! This is the intentional exception to the broader "Gobby-owned stores are
//! externally managed" rule: `gcode` owns the code-index graph projection and
//! writes FalkorDB `Code*` nodes/edges derived from its PostgreSQL index rows.

use crate::config::Context;
use crate::models::{CallRelation, ImportRelation, InheritanceRelation, Symbol};
use gobby_core::falkor::GraphClient;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

use super::connection::with_required_core_graph;
use crate::graph::report::hotspot_snapshot::{
    invalidate_after_write, invalidate_snapshots, invalidate_snapshots_query,
};
use crate::graph::typed_query::cypher_string_literal;

mod bulk;
mod deletion;
mod inheritance;
mod mutation;
mod support;
mod sync_plan;

#[cfg(test)]
pub(crate) use bulk::hold_observer;
pub(crate) use bulk::{
    BatchGate, BatchOutcome, LazySnapshotHold, SnapshotHold, SnapshotHoldFailure, Unsuspended,
};
pub(crate) use deletion::{
    NODE_LABELS, count_file_projection_nodes_query, delete_content_version_queries,
    delete_empty_file_node_query, delete_file_graph_queries, delete_file_node_query,
    delete_stale_file_graph_queries, project_file_path_queries,
};
#[cfg(test)]
pub(crate) use deletion::{
    cleanup_orphans_queries, clear_all_code_index_query, clear_project_queries,
    project_scopes_query,
};
pub(in crate::graph::code_graph) use mutation::{import_graph_items, partition_call_graph_items};

use deletion::{delete_bare_file_node_query, path_version_hashes_query};
use inheritance::partition_inheritance_graph_items;
use mutation::{SyncFileMutation, definition_graph_symbols, new_sync_token};
use support::execute_write_query;
use sync_plan::plan_sync_batches;

pub(in crate::graph::code_graph) const PROJECT_INDEXED_PROPERTIES: &[(&str, &[&str])] = &[
    ("CodeFile", &["project", "path"]),
    ("CodeSymbol", &["project", "id", "file_path"]),
    ("CodeModule", &["project", "name"]),
    ("UnresolvedCallee", &["project", "id"]),
    ("ExternalSymbol", &["project", "id"]),
];

const PROJECT_INDEXED_RELATIONSHIPS: &[(&str, &str)] = &[
    ("INHERITS", "source_file_path"),
    ("EXTENDS", "source_file_path"),
    ("IMPLEMENTS", "source_file_path"),
];

pub struct CodeGraph<'a> {
    project_id: &'a str,
    client: &'a mut GraphClient,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphOrphanCleanup {
    pub stale_files_deleted: usize,
    pub graph_nodes_deleted: usize,
}

impl<'a> CodeGraph<'a> {
    pub fn new(project_id: &'a str, client: &'a mut GraphClient) -> Self {
        Self { project_id, client }
    }

    /// The namespace this session reads and writes.
    pub(crate) fn project_id(&self) -> &str {
        self.project_id
    }

    // Eighth argument is the inheritance slice loaded by read_graph_file_facts.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_file(
        &mut self,
        file_path: &str,
        content_hash: &str,
        imports: &[ImportRelation],
        definitions: &[Symbol],
        calls: &[CallRelation],
        inheritance: &[InheritanceRelation],
        cleanup_orphans: bool,
    ) -> anyhow::Result<usize> {
        let sync_token = new_sync_token();
        let import_items = import_graph_items(file_path, imports);
        let symbols = definition_graph_symbols(definitions);
        let call_groups = partition_call_graph_items(self.project_id, file_path, calls);
        let inheritance_groups =
            partition_inheritance_graph_items(self.project_id, file_path, inheritance);
        let relationship_count = import_items.len()
            + symbols.len()
            + call_groups.symbol.len()
            + call_groups.external.len()
            + call_groups.unresolved.len()
            + inheritance_groups.row_count();
        // Issue the mutation as bounded batches so no single FalkorDB request
        // grows unbounded for pathological files (gobby-cli #678).
        for query in plan_sync_batches(SyncFileMutation {
            project_id: self.project_id,
            file_path,
            content_hash,
            symbol_count: definitions.len(),
            imports: &import_items,
            symbols: &symbols,
            calls: &call_groups,
            inheritance: &inheritance_groups,
            sync_token: &sync_token,
        })? {
            execute_write_query(self.client, query)?;
        }
        // Stale delete is token-only: every current row was just written with the
        // new sync_token, so a token mismatch alone identifies stale rows — no
        // (potentially unbounded) symbol-id list is needed.
        self.delete_stale_file_graph(file_path, content_hash, &sync_token)?;
        if cleanup_orphans {
            self.cleanup_orphans_in_batches(&mut Unsuspended, None)?
                .require_done()?;
        }
        Ok(relationship_count)
    }

    pub fn ensure_project_indexes(&mut self) -> anyhow::Result<()> {
        for (label, properties) in PROJECT_INDEXED_PROPERTIES {
            for property in *properties {
                self.client.ensure_exact_node_index(label, property)?;
            }
        }
        for (rel_type, property) in PROJECT_INDEXED_RELATIONSHIPS {
            self.client
                .ensure_exact_relationship_index(rel_type, property)?;
        }
        Ok(())
    }

    pub fn delete_stale_file_graph(
        &mut self,
        file_path: &str,
        content_hash: &str,
        sync_token: &str,
    ) -> anyhow::Result<()> {
        for query in
            delete_stale_file_graph_queries(self.project_id, file_path, content_hash, sync_token)?
        {
            execute_write_query(self.client, query)?;
        }
        Ok(())
    }

    /// Delete one content version's facts. Callers deleting many versions run
    /// [`Self::cleanup_orphans`] once per project afterwards: the sweep is
    /// O(project graph size), so it is not repeated per version.
    pub(crate) fn delete_content_version(
        &mut self,
        file_path: &str,
        content_hash: &str,
    ) -> anyhow::Result<()> {
        for query in delete_content_version_queries(self.project_id, file_path, content_hash)? {
            execute_write_query(self.client, query)?;
        }
        Ok(())
    }

    pub fn delete_file_graph(
        &mut self,
        file_path: &str,
        current_symbol_ids: &[String],
    ) -> anyhow::Result<()> {
        for query in delete_file_graph_queries(self.project_id, file_path, current_symbol_ids)? {
            execute_write_query(self.client, query)?;
        }
        Ok(())
    }

    /// Reconcile a file that currently has no graph facts: sweep this content
    /// hash's stale rows without MERGE-ing a file node, then drop the file node
    /// only if nothing anchors to it any more. Facts written under another
    /// content hash (other machines' views) survive.
    pub fn sync_no_fact_file(&mut self, file_path: &str, content_hash: &str) -> anyhow::Result<()> {
        let sync_token = new_sync_token();
        self.delete_stale_file_graph(file_path, content_hash, &sync_token)?;
        self.delete_bare_file_node(file_path)
    }

    /// The distinct content hashes of `file_path`'s graph versions, in the order the graph
    /// returns them.
    pub(crate) fn path_version_hashes(&mut self, file_path: &str) -> anyhow::Result<Vec<String>> {
        let crate::graph::typed_query::TypedQuery { cypher, params } =
            path_version_hashes_query(self.project_id, file_path)?;
        Ok(self
            .client
            .query(&cypher, Some(params))?
            .iter()
            .filter_map(|row| row.get("h").and_then(Value::as_str))
            .map(str::to_string)
            .collect())
    }

    /// Delete `file_path`'s file node only when no DEFINES or IMPORTS edge anchors to it.
    pub(crate) fn delete_bare_file_node(&mut self, file_path: &str) -> anyhow::Result<()> {
        execute_write_query(
            self.client,
            delete_bare_file_node_query(self.project_id, file_path)?,
        )
    }

    pub fn delete_file_node(&mut self, file_path: &str) -> anyhow::Result<()> {
        execute_write_query(
            self.client,
            delete_file_node_query(self.project_id, file_path)?,
        )
    }

    /// Retire only an empty shell after the caller verified no content remains.
    pub fn delete_empty_file_node(&mut self, file_path: &str) -> anyhow::Result<()> {
        execute_write_query(
            self.client,
            delete_empty_file_node_query(self.project_id, file_path)?,
        )?;
        anyhow::ensure!(
            self.count_file_projection_nodes(file_path)? == 0,
            "retired file still has graph facts: {file_path}",
        );
        Ok(())
    }

    /// Refuse graph identities absent from the exact content manifest before deletion.
    pub(crate) fn validate_file_retirement(
        &mut self,
        file_path: &str,
        symbols: &std::collections::BTreeMap<String, String>,
        hashes: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        for (kind, query) in deletion::retirement_scope_queries(self.project_id, file_path)?
            .into_iter()
            .enumerate()
        {
            let crate::graph::typed_query::TypedQuery { cypher, params } = query;
            for row in self.client.query(&cypher, Some(params))? {
                let admitted =
                    match kind {
                        0 => row.get("identities").and_then(Value::as_array).is_some_and(
                            |identities| {
                                identities.iter().all(|identity| {
                                    identity
                                        .get("symbol_id")
                                        .and_then(Value::as_str)
                                        .and_then(|id| symbols.get(id))
                                        .is_some_and(|expected| {
                                            identity.get("content_hash").and_then(Value::as_str)
                                                == Some(expected.as_str())
                                        })
                                })
                            },
                        ),
                        1 => row.get("identities").and_then(Value::as_array).is_some_and(
                            |identities| {
                                identities.iter().all(|identity| {
                                    identity
                                        .get("content_hash")
                                        .and_then(Value::as_str)
                                        .is_some_and(|hash| hashes.contains(hash))
                                })
                            },
                        ),
                        _ => {
                            row.get("other_project").and_then(Value::as_str)
                                == Some(self.project_id)
                                && row
                                    .get("relationship_type")
                                    .and_then(Value::as_str)
                                    .is_some_and(|kind| {
                                        [
                                            "DEFINES",
                                            "IMPORTS",
                                            "CALLS",
                                            "INHERITS",
                                            "EXTENDS",
                                            "IMPLEMENTS",
                                        ]
                                        .contains(&kind)
                                    })
                        }
                    };
                anyhow::ensure!(
                    admitted,
                    "unlisted graph identity or relationship for {file_path}"
                );
            }
        }
        Ok(())
    }

    /// Repeated before each deletion batch while the caller holds the project
    /// lease. Grouping by path bounds result rows even above the server row cap.
    pub(crate) fn validate_detached_retirement(
        &mut self,
        hashes: &std::collections::BTreeMap<String, BTreeSet<String>>,
    ) -> anyhow::Result<()> {
        let paths = hashes.keys().cloned().collect::<Vec<_>>();
        let query = deletion::retirement_detached_query(self.project_id, &paths)?;
        for row in self.client.query(&query.cypher, Some(query.params))? {
            let path = row
                .get("file_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("retirement graph row has no path"))?;
            let admitted_hashes = hashes
                .get(path)
                .ok_or_else(|| anyhow::anyhow!("unlisted retirement graph path: {path}"))?;
            let identities = row
                .get("identities")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("retirement graph row has no identities"))?;
            for identity in identities {
                let admitted = identity
                    .get("detached_type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| ["INHERITS", "EXTENDS", "IMPLEMENTS"].contains(&kind))
                    && identity
                        .get("content_hash")
                        .and_then(Value::as_str)
                        .is_some_and(|hash| admitted_hashes.contains(hash))
                    && identity.get("source_project").and_then(Value::as_str)
                        == Some(self.project_id)
                    && identity.get("target_project").and_then(Value::as_str)
                        == Some(self.project_id);
                anyhow::ensure!(
                    admitted,
                    "unlisted graph identity or relationship for {path}"
                );
            }
        }
        Ok(())
    }

    /// Delete the graph of every file the hub no longer indexes, then the project's orphans in
    /// bounded batches; `gate` is re-asserted before each file's deletes and each batch.
    pub(crate) fn cleanup_deleted_files(
        &mut self,
        indexed_file_paths: &HashSet<String>,
        gate: &mut impl BatchGate,
    ) -> anyhow::Result<GraphOrphanCleanup> {
        let graph_file_paths = self.project_file_paths()?;
        let stale_file_paths = graph_file_paths
            .into_iter()
            .filter(|file_path| !indexed_file_paths.contains(file_path))
            .collect::<Vec<_>>();
        let mut graph_nodes_deleted = 0;

        for file_path in &stale_file_paths {
            gate.ensure(None)?;
            graph_nodes_deleted += self.count_file_projection_nodes(file_path)?;
            self.delete_file_graph(file_path, &[])?;
            self.delete_file_node(file_path)?;
        }

        self.cleanup_orphans_in_batches(gate, None)?
            .require_done()?;
        Ok(GraphOrphanCleanup {
            stale_files_deleted: stale_file_paths.len(),
            graph_nodes_deleted,
        })
    }

    fn project_file_paths(&mut self) -> anyhow::Result<BTreeSet<String>> {
        let mut file_paths = BTreeSet::new();
        for query in project_file_path_queries(self.project_id)? {
            let crate::graph::typed_query::TypedQuery { cypher, params } = query;
            for row in self.client.query(&cypher, Some(params))? {
                if let Some(file_path) = row.get("path").and_then(Value::as_str) {
                    file_paths.insert(file_path.to_string());
                }
            }
        }
        Ok(file_paths)
    }

    fn count_file_projection_nodes(&mut self, file_path: &str) -> anyhow::Result<usize> {
        let query = count_file_projection_nodes_query(self.project_id, file_path)?;
        let crate::graph::typed_query::TypedQuery { cypher, params } = query;
        let rows = self.client.query(&cypher, Some(params))?;
        Ok(rows
            .iter()
            .map(|row| row.get("nodes").and_then(value_to_usize).unwrap_or(0))
            .sum())
    }
}

fn value_to_usize(value: &Value) -> Option<usize> {
    if let Some(value) = value.as_u64() {
        return usize::try_from(value).ok();
    }
    value.as_i64().and_then(|value| usize::try_from(value).ok())
}

#[allow(clippy::too_many_arguments)]
pub fn sync_file_graph(
    ctx: &Context,
    file_path: &str,
    content_hash: &str,
    imports: &[ImportRelation],
    definitions: &[Symbol],
    calls: &[CallRelation],
    inheritance: &[InheritanceRelation],
    cleanup_orphans: bool,
) -> anyhow::Result<usize> {
    with_code_graph(ctx, |graph| {
        graph.sync_file(
            file_path,
            content_hash,
            imports,
            definitions,
            calls,
            inheritance,
            cleanup_orphans,
        )
    })
}

pub fn sync_no_fact_file(ctx: &Context, file_path: &str, content_hash: &str) -> anyhow::Result<()> {
    with_code_graph(ctx, |graph| {
        graph.sync_no_fact_file(file_path, content_hash)
    })
}

pub fn with_code_graph<T>(
    ctx: &Context,
    f: impl FnOnce(&mut CodeGraph<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_required_core_graph(ctx, |client| {
        let result = {
            let mut graph = CodeGraph::new(&ctx.project_id, client);
            graph.ensure_project_indexes().and_then(|()| f(&mut graph))
        };
        invalidate_after_write(&ctx.project_id, result, |project| {
            invalidate_snapshots(client, project)
        })
    })
}

pub(crate) fn delete_content_version(
    ctx: &Context,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<()> {
    with_required_core_graph(ctx, |client| {
        let result =
            CodeGraph::new(&ctx.project_id, client).delete_content_version(file_path, content_hash);
        invalidate_after_write(&ctx.project_id, result, |project| {
            invalidate_snapshots(client, project)
        })
    })
}

/// The project's orphan sweep in bounded batches, with no snapshot suspension: the sweep that
/// follows an index run's graph sync.
pub fn cleanup_orphans(ctx: &Context) -> anyhow::Result<()> {
    cleanup_orphans_gated(ctx, &mut Unsuspended, None)?.require_done()?;
    Ok(())
}

/// The project's orphan sweep in bounded batches, `gate` re-asserted before each batch. A
/// budgeted caller passes its `deadline` and gets [`BatchOutcome::Deferred`] once it passes.
pub(crate) fn cleanup_orphans_gated(
    ctx: &Context,
    gate: &mut impl BatchGate,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<BatchOutcome> {
    with_code_graph(ctx, |graph| {
        graph.cleanup_orphans_in_batches(gate, deadline)
    })
}

pub(crate) fn cleanup_deleted_files(
    ctx: &Context,
    indexed_file_paths: &HashSet<String>,
    gate: &mut impl BatchGate,
) -> anyhow::Result<GraphOrphanCleanup> {
    with_code_graph(ctx, |graph| {
        graph.cleanup_deleted_files(indexed_file_paths, gate)
    })
}

/// Clear the project's namespace, re-asserting the gate before each batch.
pub(crate) fn clear_project(
    ctx: &Context,
    gate: &mut impl BatchGate,
    deadline: Option<Instant>,
) -> anyhow::Result<BatchOutcome> {
    if let Some(deadline) = deadline {
        let mut bounded = || -> anyhow::Result<BatchOutcome> {
            let config = ctx
                .falkordb
                .as_ref()
                .ok_or(super::GraphReadError::NotConfigured)?;
            let budget = bulk::orphan_graph_budget(deadline)?;
            let mut client = GraphClient::from_config_with_timeouts(
                &config.connection_config(),
                &config.graph_name,
                budget,
                budget,
            )?;
            // Invalidate before a partial delete can leave a previously cached snapshot stale.
            gate.ensure(Some(deadline))?;
            let (query, params) = invalidate_snapshots_query(&ctx.project_id);
            let params = params
                .into_iter()
                .map(|(key, value)| (key, cypher_string_literal(&value)))
                .collect();
            client.query_with_budget(&query, Some(params), bulk::orphan_graph_budget(deadline)?)?;
            CodeGraph::new(&ctx.project_id, &mut client).clear_orphan_in_batches(gate, deadline)
        };
        return match bounded() {
            Err(error)
                if error.is::<bulk::OrphanGraphDeadline>()
                    || gobby_core::falkor::suspension::SnapshotWaitDeferred::is_in(&error)
                    || Instant::now() >= deadline =>
            {
                Ok(BatchOutcome::Deferred(0))
            }
            result => result,
        };
    }
    with_required_core_graph(ctx, |client| {
        let result = CodeGraph::new(&ctx.project_id, client)
            .clear_project_in_batches(gate, None)
            .and_then(BatchOutcome::require_done)
            .map(BatchOutcome::Done);
        invalidate_after_write(&ctx.project_id, result, |project| {
            invalidate_snapshots(client, project)
        })
    })
}

#[cfg(test)]
pub(in crate::graph::code_graph) fn plan_test_sync_file(
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    inheritance: &[crate::models::InheritanceRelation],
    sync_token: &str,
) -> anyhow::Result<Vec<crate::graph::typed_query::TypedQuery>> {
    let calls = partition_call_graph_items(project_id, file_path, &[]);
    let inheritance_groups = partition_inheritance_graph_items(project_id, file_path, inheritance);
    plan_sync_batches(SyncFileMutation {
        project_id,
        file_path,
        content_hash,
        symbol_count: 0,
        imports: &[],
        symbols: &[],
        calls: &calls,
        inheritance: &inheritance_groups,
        sync_token,
    })
}
