use std::collections::BTreeSet;
use std::time::Instant;

use serde::Serialize;

use crate::commands::index::{self, IndexSyncProjectionsOutput, RunIndexLockedOutput};
use crate::config::Context;
use crate::db;
use crate::graph::code_graph::{
    GraphFileHashRead, ProjectGraphHashes, SnapshotHold, read_project_file_hashes,
};
use crate::index::api::{self, GraphSyncedFile};
use crate::index::indexer::{
    IndexRequest, LocalImportRepair, resolve_project_local_import_calls,
    resolve_project_local_import_inheritance,
};
use crate::index_lock::{self, IndexLockPolicy, IndexLockResult};
use crate::output::{self, Format};
use crate::projection::sync::{ProjectionStatus, ProjectionSyncReport};

mod backstop;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RepairMode {
    FullReindex,
    Repair,
}

impl RepairMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::FullReindex => "full_reindex",
            Self::Repair => "repair",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct LocalImportCallsSummary {
    pending: usize,
    resolved: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct LocalImportInheritanceSummary {
    pending: usize,
    resolved: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct MarkedForResyncSummary {
    promotion_owners: usize,
    graph_drift: usize,
    total: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct GraphReconcileSummary {
    checked: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped_reason: Option<String>,
    /// What the backstop for missed version retirements did; absent when the graph was not read.
    #[serde(skip_serializing_if = "Option::is_none")]
    backstop: Option<backstop::BackstopSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RepairOutput {
    project_id: String,
    mode: RepairMode,
    previous_indexer_version: Option<String>,
    indexer_version: String,
    local_import_calls: LocalImportCallsSummary,
    local_import_inheritance: LocalImportInheritanceSummary,
    marked_for_resync: MarkedForResyncSummary,
    graph_reconcile: GraphReconcileSummary,
    /// Index and projection report of the version-gated full run; absent in
    /// `repair` mode. A degraded graph or vector sync is only visible here.
    #[serde(skip_serializing_if = "Option::is_none")]
    full_reindex: Option<IndexSyncProjectionsOutput>,
    duration_ms: u64,
}

pub fn run(ctx: &Context, format: Format) -> anyhow::Result<()> {
    let started = Instant::now();
    let result =
        index_lock::with_project_lock(ctx, IndexLockPolicy::wait(), || run_locked(ctx, started))?;
    let output = match result {
        IndexLockResult::Acquired(output) => output,
        IndexLockResult::Busy(holder) => anyhow::bail!(
            "index lock is busy for project {}; wait policy did not acquire it{}",
            ctx.project_id,
            holder
                .map(|holder| format!("; {holder}"))
                .unwrap_or_default()
        ),
    };
    match format {
        Format::Json => output::print_json(&output),
        Format::Text => output::print_text(&repair_text(&output)),
    }
}

/// Runs repair under the project lock as `run` does and returns the report `run` prints as JSON,
/// so a test outside this module can read what the run reported.
#[cfg(all(test, gcode_postgres_tests))]
pub(crate) fn run_json_report(ctx: &Context) -> anyhow::Result<serde_json::Value> {
    let result = index_lock::with_project_lock(ctx, IndexLockPolicy::wait(), || {
        run_locked(ctx, Instant::now())
    })?;
    match result {
        IndexLockResult::Acquired(output) => Ok(serde_json::to_value(output)?),
        IndexLockResult::Busy(_) => anyhow::bail!(
            "index lock is busy for project {}; wait policy did not acquire it",
            ctx.project_id
        ),
    }
}

fn run_locked(ctx: &Context, started: Instant) -> anyhow::Result<RepairOutput> {
    ctx.admit_index_effect()?;
    let current_version = env!("CARGO_PKG_VERSION");
    let machine_id = gobby_core::machine::read_local_machine_id()?;
    let mut conn = db::connect_readwrite(&ctx.database_url)?;
    let previous_version = api::project_indexer_version(&mut conn, &machine_id, &ctx.project_id)?;

    if needs_full_reindex(previous_version.as_deref(), current_version) {
        drop(conn);
        // The full re-projection rewrites the whole namespace: snapshots stay suspended for the
        // run (its heartbeat keeps the hold alive), released when this branch returns or fails.
        let hold = ctx
            .falkordb
            .is_some()
            .then(|| SnapshotHold::acquire(ctx, None))
            .transpose()?;
        let result = index::run_index_locked_with_hold(
            ctx,
            IndexRequest {
                project_root: ctx.project_root.clone(),
                path_filter: None,
                explicit_files: Vec::new(),
                full: true,
                require_cpp_semantics: false,
                sync_projections: true,
            },
            hold,
        );
        if let Err(error) = result.as_ref()
            && error.is::<crate::graph::code_graph::SnapshotHoldFailure>()
        {
            let restored = db::connect_readwrite(&ctx.database_url).and_then(|mut conn| {
                ctx.write_index(&mut conn, |tx| {
                    api::restore_project_indexer_version(
                        tx,
                        &machine_id,
                        &ctx.project_id,
                        current_version,
                        previous_version.as_deref(),
                    )
                })
            });
            if let Err(restore_error) = restored {
                log::error!(
                    "failed to restore the prior indexer stamp after {error:#}: {restore_error:#}"
                );
            }
        }
        let full_reindex = match result? {
            RunIndexLockedOutput::Projections(payload) => *payload,
            RunIndexLockedOutput::IndexOnly(_) => {
                anyhow::bail!("full reindex returned no projection report")
            }
        };
        return Ok(RepairOutput {
            project_id: ctx.project_id.clone(),
            mode: RepairMode::FullReindex,
            previous_indexer_version: previous_version,
            indexer_version: current_version.to_string(),
            local_import_calls: LocalImportCallsSummary::default(),
            local_import_inheritance: LocalImportInheritanceSummary::default(),
            marked_for_resync: MarkedForResyncSummary::default(),
            graph_reconcile: GraphReconcileSummary::default(),
            full_reindex: Some(full_reindex),
            duration_ms: elapsed_ms(started),
        });
    }

    let calls = resolve_project_local_import_calls(
        &mut conn,
        ctx.index_lease.as_ref(),
        &ctx.project_id,
        &ctx.machine_id,
        None,
    )?;
    let inheritance = resolve_project_local_import_inheritance(
        &mut conn,
        ctx.index_lease.as_ref(),
        &ctx.project_id,
        &ctx.machine_id,
    )?;
    let promotion_owners = promotion_owners(&calls, &inheritance);
    let hub_files = api::graph_synced_files(&mut conn, &machine_id, &ctx.project_id)?;
    let (drift, graph_files, mut graph_reconcile) = match read_project_file_hashes(ctx)? {
        GraphFileHashRead::Available(graph_files) => (
            graph_drift(&hub_files, &graph_files),
            Some(graph_files),
            GraphReconcileSummary {
                checked: hub_files.len(),
                ..GraphReconcileSummary::default()
            },
        ),
        GraphFileHashRead::Skipped { reason } => (
            Vec::new(),
            None,
            GraphReconcileSummary {
                skipped_reason: Some(reason),
                ..GraphReconcileSummary::default()
            },
        ),
    };
    let paths = promotion_owners
        .iter()
        .cloned()
        .chain(drift.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if !paths.is_empty() {
        ctx.write_index(&mut conn, |tx| {
            api::mark_graph_unsynced(tx, &machine_id, &ctx.project_id, &paths)
        })?;
    }
    // After the drift marking, so a store failure here cannot cost it.
    graph_reconcile.backstop = graph_files
        .map(|graph_files| backstop::run_backstop(ctx, &mut conn, &graph_files))
        .transpose()?;

    Ok(RepairOutput {
        project_id: ctx.project_id.clone(),
        mode: RepairMode::Repair,
        previous_indexer_version: previous_version,
        indexer_version: current_version.to_string(),
        local_import_calls: LocalImportCallsSummary {
            pending: calls.pending,
            resolved: calls.resolved,
        },
        local_import_inheritance: LocalImportInheritanceSummary {
            pending: inheritance.pending,
            resolved: inheritance.resolved,
        },
        marked_for_resync: MarkedForResyncSummary {
            promotion_owners: promotion_owners.len(),
            graph_drift: drift.len(),
            total: paths.len(),
        },
        graph_reconcile,
        full_reindex: None,
        duration_ms: elapsed_ms(started),
    })
}

fn needs_full_reindex(stored: Option<&str>, current: &str) -> bool {
    stored != Some(current)
}

fn promotion_owners(
    calls: &LocalImportRepair,
    inheritance: &LocalImportRepair,
) -> BTreeSet<String> {
    calls
        .owners
        .iter()
        .chain(&inheritance.owners)
        .cloned()
        .collect()
}

/// The hub files whose version the graph does not hold in full: each version is checked against
/// every edge kind it writes, the same check the pin requeue makes.
fn graph_drift(hub: &[GraphSyncedFile], graph: &ProjectGraphHashes) -> Vec<String> {
    hub.iter()
        .filter(|file| !graph.holds_complete_copy(&file.file_path, &file.content_hash, file.writes))
        .map(|file| file.file_path.clone())
        .collect()
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn repair_text(output: &RepairOutput) -> String {
    let previous = output.previous_indexer_version.as_deref().unwrap_or("none");
    let skipped = output
        .graph_reconcile
        .skipped_reason
        .as_deref()
        .map(|reason| format!(", skipped={reason}"))
        .unwrap_or_default();
    let backstop = output
        .graph_reconcile
        .backstop
        .as_ref()
        .map(|summary| {
            let pins = summary
                .requeued_pins
                .map(|count| format!(", requeued_pins={count}"))
                .unwrap_or_default();
            format!(
                ", retired_versions={}, deferred_versions={}{pins}",
                summary.retired_versions, summary.deferred_versions
            )
        })
        .unwrap_or_default();
    let full = output
        .full_reindex
        .as_ref()
        .map(|payload| {
            format!(
                "\nfull reindex: indexed_files={}, skipped_files={}, degraded={}, graph={}, vector={}",
                payload.indexed_files,
                payload.skipped_files,
                payload.degraded.len(),
                projection_status_text(&payload.projections.graph),
                projection_status_text(&payload.projections.vector),
            )
        })
        .unwrap_or_default();
    format!(
        "project: {}\nmode: {}{full}\nindexer version: {} -> {}\nlocal import calls: pending={}, resolved={}\nlocal import inheritance: pending={}, resolved={}\nmarked for resync: promotion_owners={}, graph_drift={}, total={}\ngraph reconcile: checked={}{}{backstop}\nduration: {} ms",
        output.project_id,
        output.mode.as_str(),
        previous,
        output.indexer_version,
        output.local_import_calls.pending,
        output.local_import_calls.resolved,
        output.local_import_inheritance.pending,
        output.local_import_inheritance.resolved,
        output.marked_for_resync.promotion_owners,
        output.marked_for_resync.graph_drift,
        output.marked_for_resync.total,
        output.graph_reconcile.checked,
        skipped,
        output.duration_ms,
    )
}

fn projection_status_text(report: &ProjectionSyncReport) -> String {
    let status = match report.status {
        ProjectionStatus::Ok => "ok",
        ProjectionStatus::Degraded => "degraded",
        ProjectionStatus::Failed => "failed",
    };
    match &report.error {
        Some(error) => format!("{status} ({})", error.kind),
        None => status.to_string(),
    }
}

#[cfg(test)]
#[path = "repair/hold_tests.rs"]
mod hold_tests;

#[cfg(test)]
#[path = "repair/backstop_tests.rs"]
mod backstop_tests;

#[cfg(test)]
mod tests {
    use super::backstop::{
        BACKSTOP_RETIRE_LIMIT, GraphVersion, PinRequeue, ProjectedPin, plan_backstop,
        plan_pin_requeue,
    };
    use super::*;
    use crate::graph::code_graph::{GraphFileHashes, WrittenEdgeKinds};
    use crate::index::api::IndexOutcome;
    use crate::projection::sync::{ProjectionSyncError, ProjectionSyncReports};

    const SYMBOLS_ONLY: WrittenEdgeKinds = WrittenEdgeKinds {
        defines: true,
        imports: false,
    };
    const IMPORT_ONLY: WrittenEdgeKinds = WrittenEdgeKinds {
        defines: false,
        imports: true,
    };
    const BOTH_KINDS: WrittenEdgeKinds = WrittenEdgeKinds {
        defines: true,
        imports: true,
    };

    /// A hub file whose version writes DEFINES edges only.
    fn hub_file(path: &str, hash: &str) -> GraphSyncedFile {
        GraphSyncedFile {
            file_path: path.to_string(),
            content_hash: hash.to_string(),
            writes: SYMBOLS_ONLY,
        }
    }

    /// A hub file whose version writes IMPORTS edges only.
    fn import_only_hub_file(path: &str, hash: &str) -> GraphSyncedFile {
        GraphSyncedFile {
            writes: IMPORT_ONLY,
            ..hub_file(path, hash)
        }
    }

    /// A hub file whose version writes DEFINES and IMPORTS edges.
    fn both_kinds_hub_file(path: &str, hash: &str) -> GraphSyncedFile {
        GraphSyncedFile {
            writes: BOTH_KINDS,
            ..hub_file(path, hash)
        }
    }

    fn hashes(entries: &[(&str, &str)]) -> GraphFileHashes {
        let mut hashes = GraphFileHashes::new();
        for (path, hash) in entries {
            hashes
                .entry((*path).to_string())
                .or_default()
                .insert((*hash).to_string());
        }
        hashes
    }

    fn sample_output(
        mode: RepairMode,
        full_reindex: Option<IndexSyncProjectionsOutput>,
    ) -> RepairOutput {
        RepairOutput {
            project_id: "project-1".to_string(),
            mode,
            previous_indexer_version: None,
            indexer_version: "1.6.1".to_string(),
            local_import_calls: LocalImportCallsSummary {
                pending: 4,
                resolved: 3,
            },
            local_import_inheritance: LocalImportInheritanceSummary {
                pending: 2,
                resolved: 2,
            },
            marked_for_resync: MarkedForResyncSummary::default(),
            graph_reconcile: GraphReconcileSummary::default(),
            full_reindex,
            duration_ms: 7,
        }
    }

    fn projection_report(status: ProjectionStatus, error: Option<&str>) -> ProjectionSyncReport {
        ProjectionSyncReport {
            status,
            synced_files: 3,
            synced_symbols: 9,
            skipped_files: 0,
            failed_files: 0,
            degraded: error.is_some(),
            error: error.map(|kind| ProjectionSyncError {
                kind: kind.to_string(),
                message: "unavailable".to_string(),
            }),
        }
    }

    #[test]
    fn full_reindex_mode_reports_projection_outcome() {
        let payload = index::sync_projections_payload(
            &IndexOutcome {
                indexed_files: 3,
                symbols_indexed: 9,
                ..IndexOutcome::default()
            },
            ProjectionSyncReports {
                graph: projection_report(ProjectionStatus::Ok, None),
                vector: projection_report(ProjectionStatus::Failed, Some("missing_qdrant_config")),
            },
        );
        let output = sample_output(RepairMode::FullReindex, Some(payload));

        let json = serde_json::to_value(&output).expect("repair json");
        assert_eq!(json["mode"], "full_reindex");
        assert_eq!(json["full_reindex"]["indexed_files"], 3);
        assert_eq!(
            json["full_reindex"]["projections"]["vector"]["degraded"],
            true
        );
        assert_eq!(
            json["full_reindex"]["projections"]["vector"]["error"]["kind"],
            "missing_qdrant_config"
        );
        assert!(repair_text(&output).contains(
            "mode: full_reindex\nfull reindex: indexed_files=3, skipped_files=0, degraded=0, \
             graph=ok, vector=failed (missing_qdrant_config)\n"
        ));
    }

    #[test]
    fn repair_mode_omits_full_reindex_and_reports_inheritance_resolution() {
        let output = sample_output(RepairMode::Repair, None);

        let json = serde_json::to_value(&output).expect("repair json");
        assert!(json.get("full_reindex").is_none());
        assert_eq!(json["local_import_inheritance"]["resolved"], 2);
        let text = repair_text(&output);
        assert!(text.contains("local import inheritance: pending=2, resolved=2"));
        assert!(!text.contains("full reindex:"));
    }

    #[test]
    fn version_gate_requires_matching_indexer_version() {
        assert!(needs_full_reindex(None, "1.6.1"));
        assert!(needs_full_reindex(Some("1.6.0"), "1.6.1"));
        assert!(!needs_full_reindex(Some("1.6.1"), "1.6.1"));
    }

    #[test]
    fn graph_drift_finds_missing_and_stale_files() {
        let hub = [
            hub_file("missing.rs", "hash-a"),
            hub_file("stale.rs", "hash-b"),
        ];
        let graph = ProjectGraphHashes {
            defines: hashes(&[("stale.rs", "hash-old")]),
            imports: GraphFileHashes::new(),
        };
        assert_eq!(
            graph_drift(&hub, &graph),
            vec!["missing.rs".to_string(), "stale.rs".to_string()]
        );
    }

    #[test]
    fn graph_drift_accepts_current_hash_among_old_versions() {
        let hub = [hub_file("current.rs", "hash-new")];
        let graph = ProjectGraphHashes {
            defines: hashes(&[("current.rs", "hash-old"), ("current.rs", "hash-new")]),
            imports: GraphFileHashes::new(),
        };
        assert!(graph_drift(&hub, &graph).is_empty());
    }

    /// A version that writes DEFINES edges is drift when only its IMPORTS copy survives; an
    /// import-only version is checked against its IMPORTS copy, which a DEFINES copy of the same
    /// hash does not stand in for; a version that writes both kinds is drift when either is lost.
    #[test]
    fn graph_drift_checks_each_version_against_the_edges_it_writes() {
        let hub = [
            both_kinds_hub_file("both_imports_lost.rs", "hash-e"),
            both_kinds_hub_file("both_kept.rs", "hash-f"),
            hub_file("defines_lost.rs", "hash-a"),
            hub_file("defines_kept.rs", "hash-b"),
            import_only_hub_file("imports_kept.rs", "hash-c"),
            import_only_hub_file("imports_lost.rs", "hash-d"),
        ];
        let graph = ProjectGraphHashes {
            defines: hashes(&[
                ("both_imports_lost.rs", "hash-e"),
                ("both_kept.rs", "hash-f"),
                ("defines_kept.rs", "hash-b"),
                ("imports_lost.rs", "hash-d"),
            ]),
            imports: hashes(&[
                ("both_kept.rs", "hash-f"),
                ("defines_lost.rs", "hash-a"),
                ("imports_kept.rs", "hash-c"),
            ]),
        };
        assert_eq!(
            graph_drift(&hub, &graph),
            vec![
                "both_imports_lost.rs".to_string(),
                "defines_lost.rs".to_string(),
                "imports_lost.rs".to_string()
            ]
        );
    }

    fn version(path: &str, hash: &str) -> GraphVersion {
        GraphVersion {
            file_path: path.to_string(),
            content_hash: hash.to_string(),
        }
    }

    /// A projected pin whose version writes DEFINES edges only.
    fn pin(path: &str, hash: &str) -> ProjectedPin {
        ProjectedPin {
            file_path: path.to_string(),
            content_hash: hash.to_string(),
            writes: SYMBOLS_ONLY,
        }
    }

    /// A projected pin whose version writes DEFINES and IMPORTS edges.
    fn both_kinds_pin(path: &str, hash: &str) -> ProjectedPin {
        ProjectedPin {
            writes: BOTH_KINDS,
            ..pin(path, hash)
        }
    }

    /// One run retires at most 500 unreferenced versions, counting versions rather than paths and
    /// counting only versions it retires: 300 fully referenced paths sort ahead of 260 paths with
    /// two unreferenced versions each, and the run still retires 500 of those 520 in path then
    /// hash order, leaving 20 for the next run.
    #[test]
    fn backstop_caps_versions_per_run() {
        let mut graph = GraphFileHashes::new();
        let mut referenced = BTreeSet::new();
        for index in 0..300 {
            let path = format!("a{index:03}.rs");
            graph.insert(path.clone(), BTreeSet::from(["hash-kept".to_string()]));
            referenced.insert(version(&path, "hash-kept"));
        }
        for index in 0..260 {
            let path = format!("b{index:03}.rs");
            graph.insert(
                path.clone(),
                ["hash-a", "hash-b", "hash-c"]
                    .map(str::to_string)
                    .into_iter()
                    .collect(),
            );
            referenced.insert(version(&path, "hash-b"));
        }

        let plan = plan_backstop(&graph, &referenced, BACKSTOP_RETIRE_LIMIT);

        assert_eq!(
            (plan.retire.len(), plan.deferred),
            (500, 20),
            "the run retires 500 of the 520 unreferenced versions and defers the rest"
        );
        assert_eq!(
            (plan.retire.first(), plan.retire.get(1), plan.retire.last()),
            (
                Some(&version("b000.rs", "hash-a")),
                Some(&version("b000.rs", "hash-c")),
                Some(&version("b249.rs", "hash-c")),
            ),
            "the retired versions follow path then hash order"
        );
        assert!(
            plan.retire
                .iter()
                .all(|retired| !referenced.contains(retired)),
            "no referenced version is retired"
        );
    }

    /// Under the overlay's own claim, repair reads its projected pins and requeues the ones whose
    /// copy the graph does not hold in every kind the version writes: a pin whose copy is there
    /// stays projected, and one with both kinds whose DEFINES copy is lost is requeued although
    /// its IMPORTS copy survives.
    #[test]
    fn requeues_projected_pins_missing_from_graph() {
        let overlay = uuid::Uuid::new_v4();
        let graph = ProjectGraphHashes {
            defines: hashes(&[
                ("both_kept.rs", "hash-both"),
                ("kept.rs", "hash-kept"),
                ("moved.rs", "hash-overlay-own"),
            ]),
            imports: hashes(&[
                ("both_kept.rs", "hash-both"),
                ("defines_lost.rs", "hash-defines-lost"),
            ]),
        };
        let pins = vec![
            both_kinds_pin("both_kept.rs", "hash-both"),
            both_kinds_pin("defines_lost.rs", "hash-defines-lost"),
            pin("gone.rs", "hash-gone"),
            pin("kept.rs", "hash-kept"),
            pin("moved.rs", "hash-moved"),
        ];

        let requeue = plan_pin_requeue(Some(overlay), overlay, &graph, || Ok(pins))
            .expect("plan the pin requeue");

        assert_eq!(
            requeue,
            PinRequeue::Requeue(vec![
                both_kinds_pin("defines_lost.rs", "hash-defines-lost"),
                pin("gone.rs", "hash-gone"),
                pin("moved.rs", "hash-moved")
            ]),
            "the pins whose copy the graph lacks in full are requeued, the ones it holds are not"
        );
    }

    /// A session with no overlay claim, or one claiming another overlay, skips the pin requeue
    /// without reading the pins: row-level security would refuse it the writes.
    #[test]
    fn pin_requeue_is_skipped_without_the_overlay_claim() {
        let project = uuid::Uuid::new_v4();
        let graph = ProjectGraphHashes::default();
        for claim in [None, Some(uuid::Uuid::new_v4())] {
            let attempted = std::cell::Cell::new(false);

            let requeue = plan_pin_requeue(claim, project, &graph, || {
                attempted.set(true);
                Ok(vec![pin("gone.rs", "hash-gone")])
            })
            .expect("plan the pin requeue");

            assert_eq!(
                (requeue, attempted.get()),
                (PinRequeue::Skipped, false),
                "a session claiming {claim:?} instead of {project} neither reads nor requeues pins"
            );
        }
    }
}
