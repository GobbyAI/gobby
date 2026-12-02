use super::*;
use crate::index::api::{IndexDurations, IndexOutcome};
use crate::projection::sync::{
    ProjectionStatus, ProjectionSyncError, ProjectionSyncReport, ProjectionSyncReports,
};
use serde_json::Value;

#[test]
fn pluralize_handles_index_status_nouns() {
    assert_eq!(pluralize(1, "file"), "file");
    assert_eq!(pluralize(2, "file"), "files");
    assert_eq!(pluralize(1, "example"), "example");
    assert_eq!(pluralize(0, "example"), "examples");
}

#[test]
fn pluralize_leaves_unknown_nouns_unchanged() {
    assert_eq!(pluralize(2, "symbol"), "symbol");
}

fn sample_outcome() -> IndexOutcome {
    IndexOutcome {
        indexed_files: 12,
        skipped_files: 0,
        symbols_indexed: 348,
        chunks_indexed: 921,
        ..IndexOutcome::default()
    }
}

fn sample_reports() -> ProjectionSyncReports {
    ProjectionSyncReports {
        graph: ProjectionSyncReport {
            status: ProjectionStatus::Ok,
            synced_files: 12,
            synced_symbols: 348,
            skipped_files: 1,
            failed_files: 0,
            degraded: false,
            error: None,
        },
        vector: ProjectionSyncReport {
            status: ProjectionStatus::Degraded,
            synced_files: 0,
            synced_symbols: 0,
            skipped_files: 0,
            failed_files: 0,
            degraded: true,
            error: Some(ProjectionSyncError {
                kind: "missing_qdrant_config".to_string(),
                message: "Qdrant config is required".to_string(),
            }),
        },
    }
}

#[test]
fn sync_projections_json_contract() {
    let payload = sync_projections_payload(&sample_outcome(), sample_reports());

    insta::assert_json_snapshot!("sync_projections_payload", payload);
}

#[test]
fn sync_projections_text_contract() {
    let payload = sync_projections_payload(&sample_outcome(), sample_reports());
    let text = sync_projections_text(&payload).expect("text payload");

    insta::assert_snapshot!("sync_projections_text", text);
}

#[test]
fn stderr_index_progress_lifecycle_clears_bar_on_finish() {
    let mut progress = StderrIndexProgress::new(true);

    progress.start(2);
    progress.advance("src/lib.rs");
    assert!(progress.progress.bar.is_some());

    progress.finish();

    assert!(progress.progress.bar.is_none());
}

#[test]
fn stderr_projection_progress_lifecycle_clears_bar_on_finish() {
    let mut progress = StderrProjectionProgress::new(true);

    progress.start(ProjectionTarget::Graph, 2);
    progress.advance(ProjectionTarget::Graph, "src/lib.rs");
    assert!(progress.progress.bar.is_some());

    progress.finish(ProjectionTarget::Graph);

    assert!(progress.progress.bar.is_none());
}

#[test]
fn index_outcome_json_contract_redacts_durations() {
    let mut outcome = sample_outcome();
    outcome.project_id = "project-1".to_string();
    outcome.scanned_files = 14;
    outcome.imports_indexed = 41;
    outcome.calls_indexed = 73;
    outcome.unresolved_targets_indexed = 5;
    outcome.indexed_file_paths = vec!["src/main.rs".to_string(), "src/lib.rs".to_string()];
    outcome.durations = IndexDurations {
        discovery_ms: 11,
        indexing_ms: 22,
        stats_ms: 33,
        total_ms: 66,
    };
    let mut redacted = serde_json::to_value(outcome).expect("outcome serializes");
    let Value::Object(durations) = &mut redacted["durations"] else {
        panic!("durations serialize as object");
    };
    for field in ["discovery_ms", "indexing_ms", "stats_ms", "total_ms"] {
        durations.insert(
            field.to_string(),
            Value::String("[duration-ms]".to_string()),
        );
    }
    // `to_value` key order follows serde_json's `preserve_order` feature, which Cargo
    // unifies into gcode whenever one build includes a crate that enables it.
    redacted.sort_all_objects();

    insta::assert_json_snapshot!("index_outcome", redacted);
}

#[test]
fn explicit_index_outputs_report_completed_and_busy_files() -> anyhow::Result<()> {
    let completed = [std::path::PathBuf::from("src/completed.rs")];
    let busy = [std::path::PathBuf::from("src/busy.rs")];
    let outcome = sample_outcome();

    let payload = explicit_index_json_payload(&outcome, &completed, &busy)?;
    assert_eq!(
        payload["completed_files"],
        serde_json::json!(["src/completed.rs"])
    );
    assert_eq!(payload["busy_files"], serde_json::json!(["src/busy.rs"]));
    assert_eq!(payload["indexed_files"], 12);

    let text = explicit_index_text(index_text(&outcome), &completed, &busy)?;
    assert!(text.contains("completed_files: [\"src/completed.rs\"]"));
    assert!(text.contains("busy_files: [\"src/busy.rs\"]"));
    Ok(())
}

#[test]
fn index_promotion_projects_owner_on_graph_only() {
    let source = include_str!("../index.rs");
    assert!(
        source.contains("&outcome.graph_file_paths"),
        "gcode index must graph-sync promoted owners"
    );
    assert!(
        source.contains("&outcome.vector_file_paths"),
        "gcode index must vector-sync only this run's indexed files"
    );
    let sync_call = source
        .split("let projections = sync::sync_after_index_bounded(")
        .nth(1)
        .and_then(|rest| rest.split(");").next())
        .expect("sync_after_index_bounded call");
    assert!(
        !sync_call.contains("indexed_file_paths"),
        "gcode index must not pass indexed_file_paths into dual-backend sync"
    );
}

#[test]
fn index_text_reports_unsupported_file_types() {
    let mut outcome = sample_outcome();
    outcome.unsupported_file_types = vec![
        UnsupportedFileType {
            extension: ".md".to_string(),
            files: 1,
            examples: vec!["README.md".to_string()],
        },
        UnsupportedFileType {
            extension: ".txt".to_string(),
            files: 2,
            examples: vec!["notes.txt".to_string(), "docs/tasks.txt".to_string()],
        },
        UnsupportedFileType {
            extension: "extensionless".to_string(),
            files: 1,
            examples: vec!["Dockerfile".to_string()],
        },
    ];

    let text = index_text(&outcome);

    insta::assert_snapshot!("index_text_unsupported_file_types", text);
}
