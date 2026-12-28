use std::collections::BTreeSet;
use std::path::PathBuf;

use super::{RetireFailure, RetirePlan, plan_retirement, retire_overlay_paths};
use crate::config::{CodeVectorSettings, Context, FalkorConfig, ProjectIndexScope};

#[cfg(gcode_postgres_tests)]
#[path = "tests/serial_db.rs"]
mod serial_db;

fn hashes(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn referenced(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

/// A hash some selector or pin still names stays in the graph; the others are retired, and the
/// file node stays because a version survives.
#[test]
fn plan_keeps_referenced_hashes() {
    let plan = plan_retirement(
        &hashes(&["hash-old", "hash-selected", "hash-older"]),
        &referenced(&["hash-selected", "hash-not-in-graph"]),
    );

    assert_eq!(
        plan,
        RetirePlan {
            retired_hashes: hashes(&["hash-old", "hash-older"]),
            delete_file_node: false,
        },
        "only the unreferenced graph versions are retired, in graph order"
    );
}

/// When no graph version of the path is referenced, every version is retired and the bare file
/// node is deleted with them.
#[test]
fn plan_deletes_bare_file_node() {
    let plan = plan_retirement(
        &hashes(&["hash-old", "hash-older"]),
        &referenced(&["hash-not-in-graph"]),
    );

    assert_eq!(
        plan,
        RetirePlan {
            retired_hashes: hashes(&["hash-old", "hash-older"]),
            delete_file_node: true,
        },
        "a path left with no graph version loses its file node"
    );
}

/// A selected version that writes no DEFINES or IMPORTS edge has no graph hash, so retiring every
/// version the graph holds leaves no graph version, and the bare file node is deleted although a
/// selector still names the path.
#[test]
fn plan_deletes_file_node_when_the_referenced_version_writes_no_edge() {
    let plan = plan_retirement(&hashes(&["hash-old"]), &referenced(&["hash-edge-less"]));

    assert_eq!(
        plan,
        RetirePlan {
            retired_hashes: hashes(&["hash-old"]),
            delete_file_node: true,
        },
        "a referenced version with no graph edge keeps no graph version, so the file node goes"
    );
}

/// A hub connection that refuses before any path is retired.
fn refused_hub_connection(_database_url: &str) -> anyhow::Result<postgres::Client> {
    anyhow::bail!("connection refused")
}

/// A retirement pass whose hub connection fails reports a connection failure and attributes it
/// to none of the paths it was handed: it never reached any of them.
#[test]
fn a_hub_connection_failure_names_the_connection_and_no_path() {
    let overlay_id = "overlay-retire-connection".to_string();
    let ctx = Context {
        database_url: "postgresql://127.0.0.1:1/unreachable".to_string(),
        project_root: PathBuf::from("/tmp/overlay-retire-connection"),
        project_id: overlay_id.clone(),
        quiet: true,
        // Never contacted: the pass fails on its hub connection before any graph session.
        falkordb: Some(FalkorConfig {
            host: "127.0.0.1".to_string(),
            port: 26379,
            password: None,
            graph_name: "unused".to_string(),
        }),
        qdrant: None,
        embedding: None,
        code_vectors: CodeVectorSettings::default(),
        machine_id: "machine-retire-connection".to_string(),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: ProjectIndexScope::Overlay {
            overlay_project_id: overlay_id,
            overlay_root: PathBuf::from("/tmp/overlay-retire-connection"),
            parent_project_id: "parent-retire-connection".to_string(),
            parent_root: PathBuf::from("/tmp/parent-retire-connection"),
        },
    };
    let paths = vec![
        "first_deselected.rs".to_string(),
        "second_deselected.rs".to_string(),
    ];

    let failure = retire_overlay_paths(&ctx, &paths, refused_hub_connection)
        .expect_err("a refused hub connection fails the pass");

    assert_eq!(
        failure,
        RetireFailure {
            file_path: None,
            message: "open the hub connection: connection refused".to_string(),
        },
        "the failure names the hub connection and no path the pass never reached"
    );
}
