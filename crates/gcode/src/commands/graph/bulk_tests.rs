//! The bulk lifecycle commands hold the snapshot suspension for their whole run, so a failure
//! anywhere inside one still releases its hold when the error returns.

use std::path::PathBuf;

use super::{cleanup_deleted_project_graph, clear_project_graph, rebuild_project_graph};
use crate::config::{Context, FalkorConfig};
use crate::graph::code_graph::hold_observer::{HoldEvent, observe_holds};

/// A context whose graph store and hub both refuse connections (loopback port 1), so every
/// command fails on its first store call; no live store, daemon or hub is reached.
fn unreachable_ctx() -> Context {
    Context {
        database_url: "postgresql://gobby_test@127.0.0.1:1/unreachable".to_string(),
        project_root: PathBuf::from("/nonexistent"),
        project_id: "test-project".to_string(),
        quiet: true,
        falkordb: Some(FalkorConfig {
            host: "127.0.0.1".to_string(),
            port: 1,
            password: None,
            graph_name: "gcode_bulk_lifecycle_test".to_string(),
        }),
        qdrant: None,
        embedding: None,
        code_vectors: crate::config::CodeVectorSettings::default(),
        machine_id: "test-machine".to_string(),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: crate::config::ProjectIndexScope::Single,
    }
}

/// One bulk lifecycle command, its output discarded.
type Command = fn(&Context) -> anyhow::Result<()>;

#[test]
fn lifecycle_commands_hold_suspension_through_errors() {
    let ctx = unreachable_ctx();
    let commands: [(&str, Command); 3] = [
        ("graph clear", |ctx| clear_project_graph(ctx).map(drop)),
        ("graph rebuild", |ctx| rebuild_project_graph(ctx).map(drop)),
        ("graph cleanup-orphans", |ctx| {
            cleanup_deleted_project_graph(ctx).map(drop)
        }),
    ];
    for (name, command) in commands {
        let (result, events) = observe_holds(|| command(&ctx));
        assert!(result.is_err(), "{name} fails against the unreachable hub");
        assert_eq!(
            events,
            vec![HoldEvent::Acquired, HoldEvent::Released],
            "{name} acquires one snapshot hold before its work and releases it after the error"
        );
    }
}
