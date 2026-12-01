//! Repair holds the snapshot suspension in its FullReindex branch only.

mod serial_db {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::super::{RepairMode, run_locked};
    use crate::config::{Context, FalkorConfig};
    use crate::db;
    use crate::graph::code_graph::hold_observer::{
        HoldEvent, observe_holds, with_ensure_failure_after,
    };

    /// Deletes the test project's hub rows when the test ends, assertion failures included.
    struct ProjectCleanup {
        database_url: String,
        project_id: String,
    }

    impl Drop for ProjectCleanup {
        fn drop(&mut self) {
            let cleaned = db::connect_readwrite(&self.database_url)
                .and_then(|mut conn| cleanup_project(&mut conn, &self.project_id));
            if let Err(error) = cleaned {
                eprintln!("could not clean repair hold test project rows: {error:#}");
            }
        }
    }

    fn cleanup_project(conn: &mut postgres::Client, project_id: &str) -> anyhow::Result<()> {
        let project_id = db::id_param(project_id)?;
        for statement in [
            "DELETE FROM code_indexed_file_states WHERE project_id = $1",
            "DELETE FROM code_indexed_project_states WHERE project_id = $1",
            "DELETE FROM code_symbols WHERE project_id = $1",
            "DELETE FROM code_indexed_files WHERE project_id = $1",
            "DELETE FROM code_indexed_projects WHERE id = $1",
            "DELETE FROM project_checkouts WHERE project_id = $1",
            "DELETE FROM projects WHERE id = $1",
        ] {
            conn.execute(statement, &[&project_id])?;
        }
        Ok(())
    }

    /// A fresh project on the test hub whose graph store refuses connections (loopback port 1)
    /// and whose root does not exist, so repair's index and graph work fail without reaching a
    /// store.
    fn repair_ctx(database_url: &str, project_id: &str) -> Context {
        Context {
            database_url: database_url.to_string(),
            project_root: PathBuf::from("/nonexistent/gcode-repair-hold-test"),
            project_id: project_id.to_string(),
            quiet: true,
            falkordb: Some(FalkorConfig {
                host: "127.0.0.1".to_string(),
                port: 1,
                password: None,
                graph_name: "gcode_repair_hold_test".to_string(),
            }),
            qdrant: None,
            embedding: None,
            code_vectors: crate::config::CodeVectorSettings::default(),
            machine_id: gobby_core::machine::read_local_machine_id().expect("read machine id"),
            runtime_config_capture_degraded: false,
            indexing: gobby_core::config::IndexingConfig::default(),
            daemon_url: None,
            grant_ai: None,
            index_scope: crate::config::ProjectIndexScope::Single,
        }
    }

    fn fresh_project(database_url: &str) -> (String, ProjectCleanup) {
        let project_id = uuid::Uuid::new_v4().to_string();
        let cleanup = ProjectCleanup {
            database_url: database_url.to_string(),
            project_id: project_id.clone(),
        };
        (project_id, cleanup)
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn full_reindex_holds_snapshot_suspension_through_errors() {
        let database_url = crate::test_env::postgres_test_database_url("repair hold tests");
        // No project state row: no stored indexer version, so repair takes the FullReindex branch.
        let (project_id, _cleanup) = fresh_project(&database_url);
        let ctx = repair_ctx(&database_url, &project_id);

        let (result, events) = observe_holds(|| run_locked(&ctx, Instant::now()));

        assert!(result.is_err(), "the full reindex of a missing root fails");
        assert_eq!(
            events,
            vec![HoldEvent::Acquired, HoldEvent::Released],
            "the FullReindex branch acquires one snapshot hold and releases it after the error"
        );

        let mut no_store = repair_ctx(&database_url, &project_id);
        no_store.falkordb = None;
        let (result, events) = observe_holds(|| run_locked(&no_store, Instant::now()));
        assert!(result.is_err(), "the full reindex of a missing root fails");
        assert!(
            events.is_empty(),
            "with no graph store configured there is nothing to suspend: {events:?}"
        );
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn repair_retries_full_reindex_after_worker_loses_snapshot_hold() -> anyhow::Result<()> {
        let store = gobby_test_support::falkor_store::isolated_falkor()?
            .expect("isolated FalkorDB is required for the repair projection worker");
        let database_url = crate::test_env::postgres_test_database_url("repair hold tests");
        let (project_id, _cleanup) = fresh_project(&database_url);
        let root = tempfile::tempdir()?;
        let mut ctx = repair_ctx(&database_url, &project_id);
        ctx.project_root = root.path().canonicalize()?;
        std::fs::write(ctx.project_root.join("lib.rs"), "pub fn projected() {}\n")?;
        let mut conn = db::connect_readwrite(&database_url)?;
        crate::test_env::seed_test_checkout(&mut conn, &project_id, &ctx.project_root)
            .map_err(anyhow::Error::msg)?;
        let graph = FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
            graph_name: gobby_test_support::falkor_store::unique_graph_name("gcode_repair_hold"),
        };
        let mut graph_client = gobby_core::falkor::GraphClient::from_config(
            &graph.connection_config(),
            &graph.graph_name,
        )?;
        ctx.falkordb = Some(graph);

        // The index-pass and pre-sync ensures succeed. The worker's first refresh fails.
        let first = with_ensure_failure_after(2, || run_locked(&ctx, Instant::now()));
        let second = run_locked(&ctx, Instant::now());
        graph_client.delete_graph()?;

        assert_eq!(
            (
                first.as_ref().err().map(|error| format!("{error:#}")),
                second?.mode,
            ),
            (
                Some("snapshot suspension heartbeat failed: test connection lost".to_string()),
                RepairMode::FullReindex,
            ),
            "repair must surface the worker's hold failure and retry the full reindex",
        );
        Ok(())
    }

    #[test]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    #[serial_test::serial(serial_db)]
    fn incremental_repair_takes_no_snapshot_hold() {
        let database_url = crate::test_env::postgres_test_database_url("repair hold tests");
        let (project_id, _cleanup) = fresh_project(&database_url);
        let mut conn = db::connect_readwrite(&database_url).expect("connect repair test hub");
        let project_uuid = db::id_param(&project_id).expect("test project id is a uuid");
        let machine_id =
            db::id_param(&gobby_core::machine::read_local_machine_id().expect("read machine id"))
                .expect("local machine id is a uuid");
        conn.execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1)",
            &[&project_uuid],
        )
        .expect("insert indexed project identity");
        // The stored indexer version is this binary's, so repair takes its incremental branch.
        conn.execute(
            "INSERT INTO code_indexed_project_states
                (machine_id, project_id, root_path, total_files, total_symbols,
                 last_indexed_at, index_duration_ms, indexer_version)
             VALUES ($1, $2, '/nonexistent/gcode-repair-hold-test', 0, 0, NOW(), 0, $3)",
            &[&machine_id, &project_uuid, &env!("CARGO_PKG_VERSION")],
        )
        .expect("insert indexed project state");
        let ctx = repair_ctx(&database_url, &project_id);

        let (result, events) = observe_holds(|| run_locked(&ctx, Instant::now()));

        assert_eq!(
            result
                .map(|output| output.mode)
                .map_err(|error| format!("{error:#}")),
            Ok(RepairMode::Repair),
            "a stored current indexer version takes the incremental branch"
        );
        assert!(
            events.is_empty(),
            "only the FullReindex branch suspends snapshots: {events:?}"
        );
    }
}
