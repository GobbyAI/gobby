//! Repair holds the snapshot suspension in its FullReindex branch only.

mod serial_db {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::super::{RepairMode, RepairOutput, run_locked};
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
            index_lease: None,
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

    struct FullRepairFixture {
        ctx: Context,
        graph: gobby_core::falkor::GraphClient,
        _root: tempfile::TempDir,
        _cleanup: ProjectCleanup,
    }

    impl FullRepairFixture {
        fn new(sources: &[(&str, &str)]) -> anyhow::Result<Self> {
            let store = gobby_test_support::falkor_store::isolated_falkor()?
                .expect("isolated FalkorDB is required for the repair projection worker");
            let database_url = crate::test_env::postgres_test_database_url("repair hold tests");
            let (project_id, cleanup) = fresh_project(&database_url);
            let root = tempfile::tempdir()?;
            let mut ctx = repair_ctx(&database_url, &project_id);
            ctx.project_root = root.path().canonicalize()?;
            for (path, content) in sources {
                std::fs::write(ctx.project_root.join(path), content)?;
            }
            let mut conn = db::connect_readwrite(&database_url)?;
            crate::test_env::seed_test_checkout(&mut conn, &project_id, &ctx.project_root)
                .map_err(anyhow::Error::msg)?;
            let config = FalkorConfig {
                host: store.host,
                port: store.port,
                password: Some(store.password),
                graph_name: gobby_test_support::falkor_store::unique_graph_name(
                    "gcode_repair_hold",
                ),
            };
            let mut graph = gobby_core::falkor::GraphClient::from_config(
                &config.connection_config(),
                &config.graph_name,
            )?;
            // The fixture owns a graph even when a failed hold prevents every projection.
            graph.query("CREATE (:TestFixture)", None)?;
            ctx.falkordb = Some(config);
            Ok(Self {
                ctx,
                graph,
                _root: root,
                _cleanup: cleanup,
            })
        }

        fn fail_after(&self, successful_ensures: usize) -> anyhow::Result<RepairOutput> {
            with_ensure_failure_after(successful_ensures, || run_locked(&self.ctx, Instant::now()))
        }
    }

    impl Drop for FullRepairFixture {
        fn drop(&mut self) {
            if let Err(error) = self.graph.delete_graph() {
                eprintln!("could not delete the repair hold test graph: {error:#}");
            }
        }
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
        let fixture = FullRepairFixture::new(&[("lib.rs", "pub fn projected() {}\n")])?;
        // The index-pass and pre-sync ensures succeed. The worker's first refresh fails.
        let first = fixture.fail_after(2);
        let second = run_locked(&fixture.ctx, Instant::now());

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
    fn repair_checks_the_hold_before_indexing_any_file() -> anyhow::Result<()> {
        let fixture = FullRepairFixture::new(&[("lib.rs", "pub fn discovered() {}\n")])?;
        let result = fixture.fail_after(0);
        let mut conn = db::connect_readwrite(&fixture.ctx.database_url)?;
        let indexed: i64 = conn
            .query_one(
                "SELECT count(*) FROM code_indexed_file_states WHERE project_id = $1",
                &[&db::id_param(&fixture.ctx.project_id)?],
            )?
            .get(0);
        assert_eq!(indexed, 0, "the hold must be checked before indexing files");
        assert!(
            result.is_err_and(|error| error.is::<crate::graph::code_graph::SnapshotHoldFailure>()),
            "repair must report the failed pre-index hold"
        );
        Ok(())
    }

    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_checks_the_hold_before_even_an_empty_resync() -> anyhow::Result<()> {
        let fixture = FullRepairFixture::new(&[])?;
        let result = fixture.fail_after(1);
        assert!(
            result.is_err_and(|error| error.is::<crate::graph::code_graph::SnapshotHoldFailure>()),
            "repair must check the hold before beginning an empty re-sync"
        );
        Ok(())
    }

    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_checks_the_hold_between_projected_files() -> anyhow::Result<()> {
        let mut fixture = FullRepairFixture::new(&[
            ("one.rs", "pub fn first() {}\n"),
            ("two.rs", "pub fn second() {}\n"),
        ])?;
        let result = fixture.fail_after(3);
        let rows = fixture
            .graph
            .query("MATCH (n:CodeFile) RETURN count(n) AS files", None)?;
        assert_eq!(
            rows[0]["files"].as_i64(),
            Some(1),
            "the worker must recheck the hold before projecting its second file"
        );
        assert!(
            result.is_err_and(|error| error.is::<crate::graph::code_graph::SnapshotHoldFailure>()),
            "repair must report the failed per-file hold"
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
