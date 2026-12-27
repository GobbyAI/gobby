//! Repair's backstop for graph versions the retire events missed: a registry project retires a
//! bounded number of versions that no selector on any machine and no pin references, and an
//! overlay repaired under its own claim requeues the projected pins whose copy the graph lacks.

use std::collections::BTreeSet;

use anyhow::Context as _;
use postgres::GenericClient;
use serde::Serialize;

use crate::config::Context;
use crate::db;
use crate::graph::code_graph::{self, GraphFileHashes, ProjectGraphHashes, WrittenEdgeKinds};
use crate::index::api;
use crate::index::import_resolution::UNPARSED_IMPORT_PREFIX;
use crate::projection::retire;

/// The most graph versions one repair run retires; the rest wait for the next run.
pub(super) const BACKSTOP_RETIRE_LIMIT: usize = 500;

/// One graph version of a file: its path and the content hash its edges carry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct GraphVersion {
    pub(super) file_path: String,
    pub(super) content_hash: String,
}

/// The versions one backstop run retires and how many unreferenced versions it leaves for later.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct BackstopPlan {
    /// Unreferenced versions to retire, in path then hash order, at most the run's limit.
    pub(super) retire: Vec<GraphVersion>,
    /// Unreferenced versions past the limit, left for the next run.
    pub(super) deferred: usize,
}

/// Chooses, from the graph's versions, the ones no entry of `referenced` names, retiring at most
/// `limit` of them.
pub(super) fn plan_backstop(
    graph: &GraphFileHashes,
    referenced: &BTreeSet<GraphVersion>,
    limit: usize,
) -> BackstopPlan {
    let mut plan = BackstopPlan::default();
    let unreferenced = graph.iter().flat_map(|(path, hashes)| {
        hashes.iter().map(|hash| GraphVersion {
            file_path: path.clone(),
            content_hash: hash.clone(),
        })
    });
    for version in unreferenced.filter(|version| !referenced.contains(version)) {
        if plan.retire.len() < limit {
            plan.retire.push(version);
        } else {
            plan.deferred += 1;
        }
    }
    plan
}

/// A pin of the repaired overlay on this machine that records a graph projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProjectedPin {
    pub(super) file_path: String,
    pub(super) content_hash: String,
    /// The edge kinds the graph writer gives the pinned source version.
    pub(super) writes: WrittenEdgeKinds,
}

/// What repair does with the overlay's projected pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PinRequeue {
    /// The session does not claim the repaired project as its overlay, so its pins are neither
    /// read nor written.
    Skipped,
    /// Projected pins whose copy the graph lacks in full, to be marked not projected.
    Requeue(Vec<ProjectedPin>),
}

/// Decides the pin requeue for `project` from the session's overlay claim. Only a session that
/// claims `project` reads its projected pins (through `read_projected_pins`) and requeues the ones
/// whose copy `graph` does not hold in every edge kind the pinned version writes.
pub(super) fn plan_pin_requeue(
    session_claim: Option<uuid::Uuid>,
    project: uuid::Uuid,
    graph: &ProjectGraphHashes,
    read_projected_pins: impl FnOnce() -> anyhow::Result<Vec<ProjectedPin>>,
) -> anyhow::Result<PinRequeue> {
    if session_claim != Some(project) {
        return Ok(PinRequeue::Skipped);
    }
    Ok(PinRequeue::Requeue(
        read_projected_pins()?
            .into_iter()
            .filter(|pin| !graph.holds_complete_copy(&pin.file_path, &pin.content_hash, pin.writes))
            .collect(),
    ))
}

/// What the backstop did in one repair run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct BackstopSummary {
    /// Unreferenced graph versions this run retired.
    pub(super) retired_versions: usize,
    /// Unreferenced graph versions past the run's limit, left for the next run.
    pub(super) deferred_versions: usize,
    /// Projected pins marked not projected because the graph lacks their copy; absent when the
    /// session does not claim the repaired overlay and the step is skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) requeued_pins: Option<usize>,
}

/// Runs the backstop on `graph`, the project's graph versions per path and edge kind. A registry
/// project retires up to [`BACKSTOP_RETIRE_LIMIT`] versions nothing references, whichever edge
/// kind carries them, with no snapshot hold; a live overlay retires nothing. The caller holds the
/// exclusive project lock, so no selector moves while the references are read and the versions
/// deleted.
pub(super) fn run_backstop(
    ctx: &Context,
    conn: &mut postgres::Client,
    graph: &ProjectGraphHashes,
) -> anyhow::Result<BackstopSummary> {
    let project = db::id_param(&ctx.project_id)?;
    let mut summary = BackstopSummary::default();
    if !retire::retires_on_events(ctx) {
        let versions = graph.versions();
        let plan = plan_backstop(
            &versions,
            &referenced_versions(conn, &project)?,
            BACKSTOP_RETIRE_LIMIT,
        );
        retire_planned(ctx, conn, &project, &versions, &plan.retire)?;
        summary.retired_versions = plan.retire.len();
        summary.deferred_versions = plan.deferred;
    }
    let claim = db::session_overlay_claim(conn)?;
    let machine = db::id_param(&ctx.machine_id)?;
    if let PinRequeue::Requeue(pins) = plan_pin_requeue(claim, project, graph, || {
        read_projected_pins(conn, &machine, &project)
    })? {
        for pin in &pins {
            ctx.write_index(conn, |tx| requeue_pin(tx, &machine, &project, pin))?;
        }
        summary.requeued_pins = Some(pins.len());
    }
    Ok(summary)
}

/// Retires `versions` on one graph session, then deletes the file node of each path whose every
/// graph version went.
fn retire_planned(
    ctx: &Context,
    conn: &mut impl GenericClient,
    project: &uuid::Uuid,
    graph: &GraphFileHashes,
    versions: &[GraphVersion],
) -> anyhow::Result<()> {
    if versions.is_empty() {
        return Ok(());
    }
    code_graph::with_code_graph(ctx, |session| {
        for version in versions {
            retire::retire_version(
                session,
                conn,
                project,
                &version.file_path,
                &version.content_hash,
                ctx.index_lease.as_ref(),
            )?;
        }
        let touched: BTreeSet<&str> = versions
            .iter()
            .map(|version| version.file_path.as_str())
            .collect();
        for path in touched {
            let emptied = graph.get(path).is_none_or(|hashes| {
                hashes.iter().all(|hash| {
                    versions
                        .binary_search(&GraphVersion {
                            file_path: path.to_string(),
                            content_hash: hash.clone(),
                        })
                        .is_ok()
                })
            });
            if emptied {
                ctx.admit_index_effect()?;
                session.delete_bare_file_node(path)?;
            }
        }
        Ok(())
    })
}

/// Every `(path, content hash)` of `project` that a selector on any machine or a pin naming
/// `project` as its source or its overlay references.
fn referenced_versions(
    conn: &mut impl GenericClient,
    project: &uuid::Uuid,
) -> anyhow::Result<BTreeSet<GraphVersion>> {
    Ok(conn
        .query(
            "SELECT file_path, content_hash FROM code_indexed_file_states
             WHERE project_id = $1
             UNION
             SELECT file_path, content_hash FROM code_overlay_pins
             WHERE source_project_id = $1 OR overlay_project_id = $1",
            &[project],
        )
        .context("read the project's referenced versions")?
        .iter()
        .filter_map(|row| {
            Some(GraphVersion {
                file_path: row.get::<_, Option<String>>(0)?,
                content_hash: row.get::<_, Option<String>>(1)?,
            })
        })
        .collect())
}

/// The pins of `overlay` on `machine` that record a graph projection of a source version the
/// graph writer gives a DEFINES or an IMPORTS edge (symbols, or an import it keeps), in path
/// order, each with the edge kinds its version writes. Only those leave an edge the graph read
/// finds; a version with neither leaves none, so requeueing its pin would repeat on every run.
fn read_projected_pins(
    conn: &mut impl GenericClient,
    machine: &uuid::Uuid,
    overlay: &uuid::Uuid,
) -> anyhow::Result<Vec<ProjectedPin>> {
    conn.query(
        &format!(
            "SELECT * FROM (
                 SELECT p.file_path, p.content_hash, {}
                 FROM code_overlay_pins p
                 JOIN code_indexed_files f
                   ON f.project_id = p.source_project_id
                  AND f.file_path = p.file_path
                  AND f.content_hash = p.content_hash
                 WHERE p.machine_id = $1 AND p.overlay_project_id = $2 AND p.graph_projected
             ) v
             WHERE v.writes_defines OR v.writes_imports
             ORDER BY v.file_path",
            api::written_edge_kind_columns(3)
        ),
        &[machine, overlay, &UNPARSED_IMPORT_PREFIX],
    )
    .context("read the overlay's projected pins")?
    .iter()
    .map(|row| {
        Ok(ProjectedPin {
            file_path: row.try_get("file_path")?,
            content_hash: row.try_get("content_hash")?,
            writes: api::written_edge_kinds(row)?,
        })
    })
    .collect()
}

/// Marks one projected pin not projected, so the pending-pin worker projects its copy again.
fn requeue_pin(
    conn: &mut impl GenericClient,
    machine: &uuid::Uuid,
    overlay: &uuid::Uuid,
    pin: &ProjectedPin,
) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE code_overlay_pins
         SET graph_projected = false, graph_attempted_at = NULL
         WHERE machine_id = $1 AND overlay_project_id = $2 AND file_path = $3
           AND content_hash = $4",
        &[machine, overlay, &pin.file_path, &pin.content_hash],
    )
    .with_context(|| format!("requeue the pin of {}", pin.file_path))?;
    Ok(())
}
