//! Deletes the graph versions of one path that no selector on any machine and no pin
//! references any more, and resets their `graph_synced` flag so a later selection of the
//! same content projects it again.

use std::collections::BTreeSet;

use anyhow::Context as _;
use postgres::GenericClient;

use crate::config::{Context, ProjectIndexScope};
use crate::db;
use crate::graph::code_graph::{self, BatchGate, CodeGraph, SnapshotHold, SnapshotHoldFailure};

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
    /// True when no graph version of the path survived, so its bare file node was deleted.
    pub(crate) file_node_deleted: bool,
}

/// A retirement whose project and graph session name different namespaces. Its reference reads
/// and row resets would hit one project while its graph deletes hit another, so it is refused
/// before anything is read or deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamespaceMismatch {
    /// The project whose references and rows the retirement reads and resets.
    pub(crate) project: String,
    /// The namespace the graph session writes.
    pub(crate) graph_namespace: String,
}

impl std::fmt::Display for NamespaceMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing to retire versions of project {} through a graph session on namespace {}",
            self.project, self.graph_namespace
        )
    }
}

impl std::error::Error for NamespaceMismatch {}

/// Decides which of `graph_hashes` to delete given the `referenced` content hashes. The bare
/// file node goes whenever no graph version survives, including for a path with no graph
/// version at all: a version that writes no DEFINES or IMPORTS edge leaves only that node.
pub(crate) fn plan_retirement(
    graph_hashes: &[String],
    referenced: &BTreeSet<String>,
) -> RetirePlan {
    let retired_hashes: Vec<String> = graph_hashes
        .iter()
        .filter(|hash| !referenced.contains(*hash))
        .cloned()
        .collect();
    let delete_file_node = retired_hashes.len() == graph_hashes.len();
    RetirePlan {
        retired_hashes,
        delete_file_node,
    }
}

/// Deletes from the graph every version of `path` in `project` that no selector on any
/// machine and no pin references, resetting each one's `graph_synced`. The caller holds the
/// exclusive lock for the path or the exclusive project lock, so no selector moves meanwhile.
/// A `graph` session on another namespace than `project` is refused with [`NamespaceMismatch`]
/// before anything is read or deleted.
pub(crate) fn retire_unreferenced_path_versions(
    graph: &mut CodeGraph<'_>,
    conn: &mut impl GenericClient,
    project: &str,
    path: &str,
) -> anyhow::Result<RetireReport> {
    retire_path(graph, conn, project, path, None)
}

pub(super) fn retire_path(
    graph: &mut CodeGraph<'_>,
    conn: &mut impl GenericClient,
    project: &str,
    path: &str,
    lease: Option<&db::IndexLease>,
) -> anyhow::Result<RetireReport> {
    if graph.project_id() != project {
        return Err(NamespaceMismatch {
            project: project.to_string(),
            graph_namespace: graph.project_id().to_string(),
        }
        .into());
    }
    let graph_hashes = graph.path_version_hashes(path)?;
    let project_param = db::id_param(project)?;
    let plan = plan_retirement(
        &graph_hashes,
        &referenced_hashes(conn, &project_param, path)?,
    );
    for hash in &plan.retired_hashes {
        retire_version(graph, conn, &project_param, path, hash, lease)?;
    }
    if plan.delete_file_node {
        if let Some(lease) = lease {
            admit_retirement(conn, lease)?;
        }
        graph.delete_bare_file_node(path)?;
    }
    Ok(RetireReport {
        retired_hashes: plan.retired_hashes,
        file_node_deleted: plan.delete_file_node,
    })
}

/// Deletes one unreferenced version of `path` from the graph and resets its row's
/// `graph_synced`. The caller established that nothing references the version and holds the lock
/// that keeps it so, and deletes the path's bare file node once no version is left.
pub(crate) fn retire_version(
    graph: &mut CodeGraph<'_>,
    conn: &mut impl GenericClient,
    project: &uuid::Uuid,
    path: &str,
    hash: &str,
    lease: Option<&db::IndexLease>,
) -> anyhow::Result<()> {
    if let Some(lease) = lease {
        let mut tx = conn.transaction()?;
        // The leased caller uses a top-level client. Set the isolation explicitly
        // so the epoch read sees a fresh snapshot after acquiring the fence.
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")?;
        lease.guard(&mut tx)?;
        reset_retired_version(&mut tx, project, path, hash)?;
        lease.check()?;
        tx.commit()?;
        admit_retirement(conn, lease)?;
    } else {
        reset_retired_version(conn, project, path, hash)?;
    }
    graph.delete_content_version(path, hash)
}

fn admit_retirement(conn: &mut impl GenericClient, lease: &db::IndexLease) -> anyhow::Result<()> {
    let mut tx = conn.transaction()?;
    tx.batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")?;
    lease.guard(&mut tx)?;
    tx.rollback()?;
    lease.check()
}

fn reset_retired_version(
    conn: &mut impl GenericClient,
    project: &uuid::Uuid,
    path: &str,
    hash: &str,
) -> anyhow::Result<()> {
    // The row stops claiming a graph copy before the copy goes, so a failure between the two
    // leaves the version pending rather than marked projected with nothing behind it.
    conn.execute(
        "UPDATE code_indexed_files
         SET graph_synced = false, graph_sync_attempted_at = NULL
         WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
        &[project, &path, &hash],
    )
    .with_context(|| format!("reset graph_synced of retired version {path}@{hash}"))?;
    Ok(())
}

/// True when `ctx` indexes an overlay. Only overlay namespaces retire versions on events; a
/// registry project's versions stay until content GC deletes them after its retention window.
pub(crate) fn retires_on_events(ctx: &Context) -> bool {
    matches!(ctx.index_scope, ProjectIndexScope::Overlay { .. })
}

/// Retires the unreferenced graph versions of `path` in `ctx`'s overlay namespace after an event
/// unreferenced them, on the caller's graph session and connection. A registry project retires
/// nothing. The caller holds the path's exclusive lock or the exclusive project lock.
pub(crate) fn retire_after_event(
    ctx: &Context,
    graph: &mut CodeGraph<'_>,
    conn: &mut impl GenericClient,
    path: &str,
) -> anyhow::Result<()> {
    if !retires_on_events(ctx) {
        return Ok(());
    }
    let report = retire_path(graph, conn, &ctx.project_id, path, ctx.index_lease.as_ref())?;
    if !report.retired_hashes.is_empty() {
        log::debug!(
            "retired {} unreferenced graph version(s) of {path} in {} (file node deleted: {})",
            report.retired_hashes.len(),
            ctx.project_id,
            report.file_node_deleted
        );
    }
    Ok(())
}

/// Retires the unreferenced graph versions of each of `paths` in `ctx`'s overlay namespace on
/// one graph session. A registry project or an unconfigured graph retires nothing. The first
/// failure stops the pass, so a wedged store costs one failure rather than one per path; the
/// failed path and every path after it keep their versions until the overlay's namespace is
/// cleared. The caller holds the exclusive lock of every path or the exclusive project lock.
/// `connect` opens the hub connection, so a freshness refresh keeps its bounded lock waits.
/// A failure to open the hub connection or the graph session reached no path, so it names none.
pub(crate) fn retire_overlay_paths(
    ctx: &Context,
    paths: &[String],
    connect: fn(&str) -> anyhow::Result<postgres::Client>,
) -> Result<(), RetireFailure> {
    retire_overlay_paths_inner(ctx, paths, connect, None).map_err(RetireFailure::from)
}

/// Full reindex checks its hold before retiring each path. A lost hold stops the reindex;
/// other cleanup failures keep the usual degraded report with path attribution.
pub(crate) fn retire_overlay_paths_with_hold(
    ctx: &Context,
    paths: &[String],
    hold: Option<&mut SnapshotHold>,
) -> anyhow::Result<Option<RetireFailure>> {
    match retire_overlay_paths_inner(ctx, paths, db::connect_readwrite, hold) {
        Ok(()) => Ok(None),
        Err((_, error)) if error.is::<SnapshotHoldFailure>() => Err(error),
        Err(failure) => Ok(Some(RetireFailure::from(failure))),
    }
}

fn retire_overlay_paths_inner(
    ctx: &Context,
    paths: &[String],
    connect: fn(&str) -> anyhow::Result<postgres::Client>,
    mut hold: Option<&mut SnapshotHold>,
) -> Result<(), (Option<String>, anyhow::Error)> {
    if paths.is_empty() || !retires_on_events(ctx) || ctx.falkordb.is_none() {
        return Ok(());
    }
    let mut current: Option<&str> = None;
    let result = connect(&ctx.database_url)
        .context("open the hub connection")
        .and_then(|mut conn| {
            code_graph::with_code_graph(ctx, |graph| {
                for path in paths {
                    current = Some(path.as_str());
                    if let Some(hold) = &mut hold {
                        hold.ensure(None)?;
                    }
                    retire_after_event(ctx, graph, &mut conn, path)?;
                }
                Ok(())
            })
        });
    result.map_err(|error| (current.map(str::to_string), error))
}

/// A retirement pass that failed and why, with the path it failed on when the failure is one
/// path's. A failure that reached no path, such as a refused hub connection, has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetireFailure {
    pub(crate) file_path: Option<String>,
    pub(crate) message: String,
}

impl From<(Option<String>, anyhow::Error)> for RetireFailure {
    fn from((file_path, error): (Option<String>, anyhow::Error)) -> Self {
        Self {
            file_path,
            message: format!("{error:#}"),
        }
    }
}

/// The content hashes of `path` that a selector on any machine or a pin naming `project` as
/// its source or its overlay still references.
fn referenced_hashes(
    conn: &mut impl GenericClient,
    project: &uuid::Uuid,
    path: &str,
) -> anyhow::Result<BTreeSet<String>> {
    let query = if db::session_overlay_claim(conn)? == Some(*project) {
        "SELECT content_hash FROM code_indexed_file_states
         WHERE project_id = $1 AND file_path = $2
         UNION
         SELECT content_hash FROM code_overlay_pins
         WHERE source_project_id = $1 AND file_path = $2
         UNION
         SELECT * FROM gobby_agent_auth.code_overlay_retirement_pin_hashes($1, $2)"
    } else {
        "SELECT content_hash FROM code_indexed_file_states
         WHERE project_id = $1 AND file_path = $2
         UNION
         SELECT content_hash FROM code_overlay_pins
         WHERE (source_project_id = $1 OR overlay_project_id = $1) AND file_path = $2"
    };
    Ok(conn
        .query(query, &[project, &path])
        .with_context(|| format!("read the references of {path}"))?
        .iter()
        .filter_map(|row| row.get::<_, Option<String>>(0))
        .collect())
}
