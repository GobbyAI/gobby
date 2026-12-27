//! Repair's backstop against the PostgreSQL test hub and the isolated graph store
//! (`gobby_test_support::falkor_store`), run as the managed role of a maintenance principal so
//! row-level security applies. The backstop takes no snapshot hold, so the store's save schedule is
//! not touched. Skipped when `GOBBY_TEST_FALKOR_PASSWORD` is unset.

mod serial_db {
    use std::collections::{BTreeSet, HashMap};
    use std::time::Instant;

    use super::super::{RepairMode, run_locked};
    use crate::config::{Context, FalkorConfig, ProjectIndexScope};
    use crate::db;
    use crate::graph::code_graph::CodeGraph;
    use crate::graph::code_graph::hold_observer::observe_holds;
    use crate::index::api;
    use crate::index::import_resolution::UNPARSED_IMPORT_PREFIX;
    use crate::models::{CallRelation, CallTargetKind, ImportRelation, IndexedFile, Symbol};
    use crate::projection::sync::pinned;
    use crate::visibility::grant_fixture::{
        MaintenancePrincipal, RegisteredWorktree, path_overlay_id,
    };
    use crate::visibility::pin_fixture::PinFixture;
    use gobby_core::falkor::GraphClient;

    /// Drops the uniquely named graph when the test ends, assertion failures included.
    struct LiveGraph(GraphClient);

    impl Drop for LiveGraph {
        fn drop(&mut self) {
            if let Err(error) = self.0.delete_graph() {
                eprintln!("could not delete the repair backstop test graph: {error:#}");
            }
        }
    }

    /// The isolated store's config with a graph unique to this test, and a client on it, or
    /// `None` when the isolated store is unconfigured and the test skips.
    fn live_graph(prefix: &str) -> anyhow::Result<Option<(FalkorConfig, LiveGraph)>> {
        let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
            return Ok(None);
        };
        let config = FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
            graph_name: gobby_test_support::falkor_store::unique_graph_name(prefix),
        };
        let client = GraphClient::from_config(&config.connection_config(), &config.graph_name)?;
        Ok(Some((config, LiveGraph(client))))
    }

    fn path_params(project: &str, path: &str) -> HashMap<String, String> {
        HashMap::from([
            ("project".to_string(), format!("'{project}'")),
            ("path".to_string(), format!("'{path}'")),
        ])
    }

    /// The content hashes of `path`'s DEFINES and IMPORTS edges in `project`'s namespace.
    fn graph_hashes(
        client: &mut GraphClient,
        project: &str,
        path: &str,
    ) -> anyhow::Result<BTreeSet<String>> {
        Ok(client
            .query(
                "MATCH (:CodeFile {project: $project, path: $path})-[r:DEFINES|IMPORTS]->()
                 RETURN DISTINCT r.content_hash AS h",
                Some(path_params(project, path)),
            )?
            .iter()
            .filter_map(|row| row.get("h").and_then(serde_json::Value::as_str))
            .map(str::to_string)
            .collect())
    }

    /// The number of `path` nodes in `project`'s namespace: its file node and its symbols.
    fn path_node_count(client: &mut GraphClient, project: &str, path: &str) -> anyhow::Result<i64> {
        Ok(client
            .query(
                "MATCH (n {project: $project}) WHERE n.path = $path OR n.file_path = $path
                 RETURN count(n) AS c",
                Some(path_params(project, path)),
            )?
            .first()
            .and_then(|row| row.get("c"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1))
    }

    /// Writes the SQL facts of `(source, path, hash)` into `namespace`'s graph through the
    /// production writer, as a projection of that version (or a pinned copy of it) would.
    fn project_version(
        conn: &mut postgres::Client,
        client: &mut GraphClient,
        namespace: &str,
        source: &str,
        path: &str,
        hash: &str,
    ) -> anyhow::Result<()> {
        let facts = db::read_version_graph_facts(conn, source, path, hash)?;
        CodeGraph::new(namespace, client).sync_file(
            &facts.file_path,
            &facts.content_hash,
            &facts.imports,
            &facts.definitions,
            &facts.calls,
            &facts.inheritance,
            false,
        )?;
        Ok(())
    }

    /// Seeds each of `hashes` as a version of `path` in `project` in that order, so the last one
    /// holds this machine's selector, and projects each into `project`'s namespace.
    fn seed_versions(
        fixture: &mut PinFixture,
        client: &mut GraphClient,
        project: &str,
        path: &str,
        hashes: &[&str],
    ) -> anyhow::Result<()> {
        for hash in hashes {
            fixture.version(
                project,
                path,
                hash,
                &format!("fn_{}", hash.replace('-', "_")),
            )?;
            project_version(&mut fixture.conn, client, project, project, path, hash)?;
        }
        Ok(())
    }

    /// Records every version row of `project` as projected and stamps this binary's indexer
    /// version on its state row, so repair takes its incremental branch.
    fn mark_projected_and_current(
        conn: &mut postgres::Client,
        machine_id: &str,
        project: &str,
    ) -> anyhow::Result<()> {
        let project = db::id_param(project)?;
        conn.execute(
            "UPDATE code_indexed_files SET graph_synced = true, graph_sync_attempted_at = now()
             WHERE project_id = $1",
            &[&project],
        )?;
        conn.execute(
            "UPDATE code_indexed_project_states SET indexer_version = $3
             WHERE machine_id = $1 AND project_id = $2",
            &[
                &db::id_param(machine_id)?,
                &project,
                &env!("CARGO_PKG_VERSION"),
            ],
        )?;
        Ok(())
    }

    /// `(graph_synced, graph_sync_attempted_at IS NULL)` of one version row.
    fn sync_flags(
        conn: &mut postgres::Client,
        project: &str,
        path: &str,
        hash: &str,
    ) -> anyhow::Result<(bool, bool)> {
        let row = conn.query_one(
            "SELECT graph_synced, graph_sync_attempted_at IS NULL FROM code_indexed_files
             WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
            &[&db::id_param(project)?, &path, &hash],
        )?;
        Ok((row.get(0), row.get(1)))
    }

    /// `(graph_projected, graph_attempted_at IS NULL)` of `overlay`'s pin of `path`.
    fn pin_flags(
        conn: &mut postgres::Client,
        overlay: &str,
        path: &str,
    ) -> anyhow::Result<(bool, bool)> {
        let row = conn.query_one(
            "SELECT graph_projected, graph_attempted_at IS NULL FROM code_overlay_pins
             WHERE overlay_project_id = $1 AND file_path = $2",
            &[&db::id_param(overlay)?, &path],
        )?;
        Ok((row.get(0), row.get(1)))
    }

    fn set(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    /// The registry path with versions referenced in every way the backstop must honour.
    const PATH: &str = "backstop.rs";
    /// A registry path whose selector is gone.
    const DELETED: &str = "deleted.rs";
    /// A registry path the graph holds from earlier history with no hub row at all.
    const RESIDUE: &str = "residue.rs";
    /// A registry path the graph holds only as IMPORTS edges, with no hub row.
    const IMPORTS_ONLY: &str = "imports_only.rs";

    /// Nightly repair of a registry project, under the maintenance grant it runs with, retires
    /// every graph version no selector on any machine and no pin names: the replaced version of
    /// a selected file (its row reset), a file whose selector is gone, and graph-only residue
    /// whether it carries DEFINES or only IMPORTS edges. The versions selected here or on another
    /// machine and the version an overlay pins stay, and the run takes no snapshot hold.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_backstop_deletes_unselected_versions() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_backstop")? else {
            return Ok(());
        };
        let mut fixture = PinFixture::new()?;
        let registry = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        seed_versions(
            &mut fixture,
            &mut live.0,
            &registry,
            PATH,
            &["hash-old", "hash-pinned", "hash-elsewhere", "hash-current"],
        )?;
        fixture.pin(&registry, PATH, "hash-pinned")?;
        let foreign = uuid::Uuid::new_v4().to_string();
        crate::test_env::seed_test_machine(&mut fixture.conn, &foreign)
            .map_err(anyhow::Error::msg)?;
        let root = std::path::Path::new("/tmp/pin-test");
        api::upsert_project_seed(
            &mut fixture.conn,
            &foreign,
            &registry,
            root,
            api::IndexWriteMode::Overlay,
        )?;
        api::file_state::upsert_file_state(
            &mut fixture.conn,
            &foreign,
            &IndexedFile {
                id: IndexedFile::make_id(&registry, PATH, "hash-elsewhere"),
                project_id: registry.clone(),
                file_path: PATH.to_string(),
                language: "rust".to_string(),
                content_hash: "hash-elsewhere".to_string(),
                symbol_count: 1,
                byte_size: 1,
                indexed_at: String::new(),
            },
            root,
            api::IndexWriteMode::Overlay,
        )?;
        seed_versions(
            &mut fixture,
            &mut live.0,
            &registry,
            DELETED,
            &["hash-gone"],
        )?;
        fixture.conn.execute(
            "DELETE FROM code_indexed_file_states WHERE project_id = $1 AND file_path = $2",
            &[&db::id_param(&registry)?, &DELETED],
        )?;
        live.0.query(
            &format!(
                "CREATE (:CodeFile {{project: '{registry}', path: '{RESIDUE}'}})
                        -[:DEFINES {{content_hash: 'hash-residue'}}]->
                        (:CodeSymbol {{project: '{registry}', id: 'residue-symbol',
                                       file_path: '{RESIDUE}',
                                       file_content_hash: 'hash-residue'}})"
            ),
            None,
        )?;
        CodeGraph::new(&registry, &mut live.0).sync_file(
            IMPORTS_ONLY,
            "hash-imports",
            &[ImportRelation {
                file_path: IMPORTS_ONLY.to_string(),
                module_name: "imported_module".to_string(),
            }],
            &[],
            &[],
            &[],
            false,
        )?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &registry)?;
        assert_eq!(
            graph_hashes(&mut live.0, &registry, IMPORTS_ONLY)?,
            set(&["hash-imports"]),
            "the imports-only residue is in the graph before the repair"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let principal =
            MaintenancePrincipal::issue(&mut fixture.conn, &owner_database_url, &registry, None)?;
        let ctx = Context {
            database_url: principal.database_url.clone(),
            project_id: registry.clone(),
            falkordb: Some(config),
            index_scope: ProjectIndexScope::Single,
            ..fixture.ctx.clone()
        };

        let (result, events) = observe_holds(|| run_locked(&ctx, Instant::now()));

        let output = result.map_err(|error| anyhow::anyhow!("repair failed: {error:#}"))?;
        assert_eq!(
            (output.mode, output.graph_reconcile.skipped_reason.clone()),
            (RepairMode::Repair, None),
            "repair takes its incremental branch and reads the graph: {output:?}"
        );
        assert!(
            events.is_empty(),
            "the backstop takes no snapshot hold: {events:?}"
        );
        let kept = graph_hashes(&mut live.0, &registry, PATH)?;
        assert!(
            ["hash-pinned", "hash-elsewhere", "hash-current"]
                .iter()
                .all(|hash| kept.contains(*hash)),
            "the pinned version, the one another machine selects and the selected one stay: \
             {kept:?}"
        );
        assert_eq!(
            sync_flags(&mut fixture.conn, &registry, PATH, "hash-current")?,
            (true, false),
            "the selected version keeps its projection flag"
        );
        assert_eq!(
            kept,
            set(&["hash-pinned", "hash-elsewhere", "hash-current"]),
            "the version nothing references is retired from the graph"
        );
        assert_eq!(
            sync_flags(&mut fixture.conn, &registry, PATH, "hash-old")?,
            (false, true),
            "the retired version's row no longer claims a graph copy and records no attempt"
        );
        for path in [DELETED, RESIDUE, IMPORTS_ONLY] {
            assert_eq!(
                path_node_count(&mut live.0, &registry, path)?,
                0,
                "no file node or symbol of unreferenced {path} is left in the graph"
            );
            assert!(
                graph_hashes(&mut live.0, &registry, path)?.is_empty(),
                "no version of unreferenced {path} is left in the graph"
            );
        }
        Ok(())
    }

    /// Repair of an overlay requeues the projected pins whose copy the graph lacks only when its
    /// session claims that overlay. Under the overlay's maintenance grant with no claim (the
    /// orphan sweep's grant shape) the step is skipped and the run succeeds with the pins
    /// untouched. Under a binding that claims the overlay the pin whose copy is missing is
    /// requeued and the one whose copy is there stays projected. Neither run retires the overlay's
    /// own replaced version: live overlays get no periodic backstop.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_requeues_projected_pins_missing_from_graph_only_under_overlay_claim()
    -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_pin_requeue")? else {
            return Ok(());
        };
        let worktree_path = format!("/tmp/gcode-repair-claim-{}", uuid::Uuid::new_v4().simple());
        let mut fixture = PinFixture::with_overlay_id(path_overlay_id(&worktree_path))?;
        let overlay = fixture.ctx.project_id.clone();
        let parent = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        fixture.version(&parent, "kept.rs", "hash-kept", "fn_kept")?;
        fixture.version(&parent, "moved.rs", "hash-moved", "fn_moved")?;
        fixture.pin(&parent, "kept.rs", "hash-kept")?;
        fixture.pin(&parent, "moved.rs", "hash-moved")?;
        project_version(
            &mut fixture.conn,
            &mut live.0,
            &overlay,
            &parent,
            "kept.rs",
            "hash-kept",
        )?;
        fixture.conn.execute(
            "UPDATE code_overlay_pins SET graph_projected = true, graph_attempted_at = now()
             WHERE overlay_project_id = $1",
            &[&db::id_param(&overlay)?],
        )?;
        seed_versions(
            &mut fixture,
            &mut live.0,
            &overlay,
            "own.rs",
            &["hash-own-old", "hash-own-new"],
        )?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &overlay)?;
        let owner_database_url = fixture.ctx.database_url.clone();
        let repair_as = |database_url: &str| {
            let ctx = Context {
                database_url: database_url.to_string(),
                falkordb: Some(config.clone()),
                ..fixture.ctx.clone()
            };
            run_locked(&ctx, Instant::now())
                .map(|output| output.mode)
                .map_err(|error| format!("{error:#}"))
        };

        let unclaimed =
            MaintenancePrincipal::issue(&mut fixture.conn, &owner_database_url, &overlay, None)?;
        assert_eq!(
            repair_as(&unclaimed.database_url),
            Ok(RepairMode::Repair),
            "repair under the overlay's grant with no claim succeeds"
        );
        drop(unclaimed);
        for path in ["kept.rs", "moved.rs"] {
            assert_eq!(
                pin_flags(&mut fixture.conn, &overlay, path)?,
                (true, false),
                "a session without the overlay's claim leaves the pin of {path} untouched"
            );
        }

        let _worktree = RegisteredWorktree::register(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            &worktree_path,
        )?;
        let claimed = MaintenancePrincipal::issue(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            Some(&overlay),
        )?;
        assert_eq!(
            repair_as(&claimed.database_url),
            Ok(RepairMode::Repair),
            "repair under a binding that claims the overlay succeeds"
        );
        assert_eq!(
            graph_hashes(&mut live.0, &overlay, "own.rs")?,
            set(&["hash-own-old", "hash-own-new"]),
            "repair retires nothing in a live overlay's namespace"
        );
        assert_eq!(
            pin_flags(&mut fixture.conn, &overlay, "kept.rs")?,
            (true, false),
            "the pin whose copy the graph holds stays projected"
        );
        assert_eq!(
            pin_flags(&mut fixture.conn, &overlay, "moved.rs")?,
            (false, true),
            "the pin whose copy the graph lacks is requeued with no attempt recorded"
        );
        Ok(())
    }

    /// Projects `overlay`'s pin of `path` into its namespace through the pinned graph worker's
    /// own attempt, as the pending-pin sync does after a requeue.
    fn project_pin(
        conn: &mut postgres::Client,
        client: &mut GraphClient,
        overlay: &str,
        path: &str,
    ) -> anyhow::Result<()> {
        let attempt = pinned::begin_graph_attempt(conn, overlay, path)?
            .ok_or_else(|| anyhow::anyhow!("no pin of {path} to project"))?;
        pinned::sync_graph_attempt(
            &mut CodeGraph::new(overlay, client),
            conn,
            overlay,
            path,
            &attempt,
            None,
        )?
        .ok_or_else(|| anyhow::anyhow!("the projection of the pin of {path} was superseded"))?;
        Ok(())
    }

    /// A pinned version with no symbols and no imports writes no DEFINES or IMPORTS edge, so the
    /// graph read never finds its copy. Repair under the overlay's claim must not requeue such a
    /// pin on every run: after the first claimed repair and the pending-pin sync that follows
    /// it, a second claimed repair leaves the pin projected and requeues nothing. A pin with
    /// symbols whose copy the graph lacks is still requeued.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_does_not_requeue_an_edgeless_pin_on_every_claimed_run() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_edgeless_pin")? else {
            return Ok(());
        };
        let worktree_path = format!(
            "/tmp/gcode-repair-edgeless-{}",
            uuid::Uuid::new_v4().simple()
        );
        let mut fixture = PinFixture::with_overlay_id(path_overlay_id(&worktree_path))?;
        let overlay = fixture.ctx.project_id.clone();
        let parent = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        let empty = IndexedFile {
            id: IndexedFile::make_id(&parent, "empty.rs", "hash-empty"),
            project_id: parent.clone(),
            file_path: "empty.rs".to_string(),
            language: "rust".to_string(),
            content_hash: "hash-empty".to_string(),
            symbol_count: 0,
            byte_size: 0,
            indexed_at: String::new(),
        };
        api::upsert_file(&mut fixture.conn, &empty)?;
        api::file_state::upsert_file_state(
            &mut fixture.conn,
            &machine_id,
            &empty,
            &fixture.ctx.project_root,
            api::IndexWriteMode::Overlay,
        )?;
        fixture.pin(&parent, "empty.rs", "hash-empty")?;
        project_pin(&mut fixture.conn, &mut live.0, &overlay, "empty.rs")?;
        fixture.version(&parent, "missing.rs", "hash-missing", "fn_missing")?;
        fixture.pin(&parent, "missing.rs", "hash-missing")?;
        fixture.conn.execute(
            "UPDATE code_overlay_pins SET graph_projected = true, graph_attempted_at = now()
             WHERE overlay_project_id = $1 AND file_path = 'missing.rs'",
            &[&db::id_param(&overlay)?],
        )?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &overlay)?;
        assert_eq!(
            (
                pin_flags(&mut fixture.conn, &overlay, "empty.rs")?,
                graph_hashes(&mut live.0, &overlay, "empty.rs")?,
            ),
            ((true, false), BTreeSet::new()),
            "the edge-less pin is projected and leaves no DEFINES or IMPORTS edge"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let _worktree = RegisteredWorktree::register(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            &worktree_path,
        )?;
        let claimed = MaintenancePrincipal::issue(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            Some(&overlay),
        )?;
        let ctx = Context {
            database_url: claimed.database_url.clone(),
            falkordb: Some(config),
            ..fixture.ctx.clone()
        };

        let first = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("first claimed repair failed: {error:#}"))?;
        assert_eq!(
            pin_flags(&mut fixture.conn, &overlay, "missing.rs")?,
            (false, true),
            "the first claimed repair requeues the pin with symbols whose copy the graph lacks"
        );
        project_pin(&mut fixture.conn, &mut live.0, &overlay, "empty.rs")?;
        let second = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("second claimed repair failed: {error:#}"))?;

        for output in [&first, &second] {
            assert_eq!(
                (
                    output.mode,
                    output.graph_reconcile.skipped_reason.clone(),
                    output
                        .graph_reconcile
                        .backstop
                        .as_ref()
                        .map(|backstop| backstop.requeued_pins.is_some()),
                ),
                (RepairMode::Repair, None, Some(true)),
                "each claimed repair reads the graph and runs the pin requeue: {output:?}"
            );
        }
        assert_eq!(
            (
                pin_flags(&mut fixture.conn, &overlay, "empty.rs")?,
                second
                    .graph_reconcile
                    .backstop
                    .as_ref()
                    .and_then(|backstop| backstop.requeued_pins),
            ),
            ((true, false), Some(0)),
            "the second claimed repair leaves the edge-less pin projected and requeues nothing"
        );
        Ok(())
    }

    /// Records a version of `path` in `project` with no symbols and one import, selected on this
    /// machine.
    fn import_only_version(
        fixture: &mut PinFixture,
        project: &str,
        path: &str,
        hash: &str,
    ) -> anyhow::Result<()> {
        symbol_free_version(fixture, project, path, hash, "imported_module")
    }

    /// Records a version of `path` in `project` with no symbols and a single import row naming
    /// `module`, selected on this machine.
    fn symbol_free_version(
        fixture: &mut PinFixture,
        project: &str,
        path: &str,
        hash: &str,
        module: &str,
    ) -> anyhow::Result<()> {
        let file = IndexedFile {
            id: IndexedFile::make_id(project, path, hash),
            project_id: project.to_string(),
            file_path: path.to_string(),
            language: "rust".to_string(),
            content_hash: hash.to_string(),
            symbol_count: 0,
            byte_size: 1,
            indexed_at: String::new(),
        };
        api::upsert_file(&mut fixture.conn, &file)?;
        api::file_state::upsert_file_state(
            &mut fixture.conn,
            &fixture.ctx.machine_id,
            &file,
            &fixture.ctx.project_root,
            api::IndexWriteMode::Overlay,
        )?;
        api::upsert_imports(
            &mut fixture.conn,
            project,
            path,
            hash,
            &[ImportRelation {
                file_path: path.to_string(),
                module_name: module.to_string(),
            }],
        )?;
        Ok(())
    }

    /// A pinned version with imports but no symbols writes IMPORTS edges, so the graph read finds
    /// its copy. Repair under the overlay's claim requeues such a pin when its copy is missing and
    /// leaves it projected once the copy is back; a projected import-only pin whose copy the graph
    /// holds is never requeued.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_requeues_an_import_only_pin_whose_copy_is_missing() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_import_only_pin")? else {
            return Ok(());
        };
        let worktree_path = format!(
            "/tmp/gcode-repair-import-only-{}",
            uuid::Uuid::new_v4().simple()
        );
        let mut fixture = PinFixture::with_overlay_id(path_overlay_id(&worktree_path))?;
        let overlay = fixture.ctx.project_id.clone();
        let parent = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        import_only_version(&mut fixture, &parent, "importer.rs", "hash-importer")?;
        fixture.pin(&parent, "importer.rs", "hash-importer")?;
        project_pin(&mut fixture.conn, &mut live.0, &overlay, "importer.rs")?;
        import_only_version(&mut fixture, &parent, "lost.rs", "hash-lost")?;
        fixture.pin(&parent, "lost.rs", "hash-lost")?;
        fixture.conn.execute(
            "UPDATE code_overlay_pins SET graph_projected = true, graph_attempted_at = now()
             WHERE overlay_project_id = $1 AND file_path = 'lost.rs'",
            &[&db::id_param(&overlay)?],
        )?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &overlay)?;
        assert_eq!(
            (
                pin_flags(&mut fixture.conn, &overlay, "importer.rs")?,
                graph_hashes(&mut live.0, &overlay, "importer.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "lost.rs")?,
                graph_hashes(&mut live.0, &overlay, "lost.rs")?,
            ),
            (
                (true, false),
                set(&["hash-importer"]),
                (true, false),
                BTreeSet::new(),
            ),
            "both import-only pins are projected; only the first has its IMPORTS copy"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let _worktree = RegisteredWorktree::register(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            &worktree_path,
        )?;
        let claimed = MaintenancePrincipal::issue(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            Some(&overlay),
        )?;
        let ctx = Context {
            database_url: claimed.database_url.clone(),
            falkordb: Some(config),
            ..fixture.ctx.clone()
        };
        let requeued = |output: &super::super::RepairOutput| {
            output
                .graph_reconcile
                .backstop
                .as_ref()
                .and_then(|backstop| backstop.requeued_pins)
        };

        let first = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("first claimed repair failed: {error:#}"))?;
        assert_eq!(
            (
                pin_flags(&mut fixture.conn, &overlay, "lost.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "importer.rs")?,
                requeued(&first),
            ),
            ((false, true), (true, false), Some(1)),
            "the first claimed repair requeues only the import-only pin whose copy is missing"
        );
        project_pin(&mut fixture.conn, &mut live.0, &overlay, "lost.rs")?;
        let second = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("second claimed repair failed: {error:#}"))?;
        assert_eq!(
            (
                graph_hashes(&mut live.0, &overlay, "lost.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "lost.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "importer.rs")?,
                requeued(&second),
            ),
            (set(&["hash-lost"]), (true, false), (true, false), Some(0)),
            "once the copy is back the second claimed repair requeues nothing"
        );
        Ok(())
    }

    /// A symbol-free version whose only import row is unparsed, or names an empty module, writes
    /// no IMPORTS edge: the graph writer drops both kinds of row. Likewise a version whose only
    /// symbol has an empty name writes no DEFINES edge. Such a projected pin has no copy the graph
    /// read can find, and no claimed repair run may requeue it.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_never_requeues_a_pin_whose_only_imports_write_no_edge() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_unparsed_pin")? else {
            return Ok(());
        };
        let worktree_path = format!(
            "/tmp/gcode-repair-unparsed-{}",
            uuid::Uuid::new_v4().simple()
        );
        let mut fixture = PinFixture::with_overlay_id(path_overlay_id(&worktree_path))?;
        let overlay = fixture.ctx.project_id.clone();
        let parent = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        let unparsed_module = format!("{UNPARSED_IMPORT_PREFIX}use broken::{{");
        for (path, hash, module) in [
            ("unparsed.rs", "hash-unparsed", unparsed_module.as_str()),
            ("blank.rs", "hash-blank", ""),
        ] {
            symbol_free_version(&mut fixture, &parent, path, hash, module)?;
            fixture.pin(&parent, path, hash)?;
            project_pin(&mut fixture.conn, &mut live.0, &overlay, path)?;
        }
        // One symbol with an empty name and one import naming an empty module.
        fixture.version(&parent, "nameless.rs", "hash-nameless", "")?;
        fixture.pin(&parent, "nameless.rs", "hash-nameless")?;
        project_pin(&mut fixture.conn, &mut live.0, &overlay, "nameless.rs")?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &overlay)?;
        for path in ["unparsed.rs", "blank.rs", "nameless.rs"] {
            assert_eq!(
                (
                    pin_flags(&mut fixture.conn, &overlay, path)?,
                    graph_hashes(&mut live.0, &overlay, path)?,
                ),
                ((true, false), BTreeSet::new()),
                "the pin of {path} is projected and leaves no DEFINES or IMPORTS edge"
            );
        }
        let owner_database_url = fixture.ctx.database_url.clone();
        let _worktree = RegisteredWorktree::register(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            &worktree_path,
        )?;
        let claimed = MaintenancePrincipal::issue(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            Some(&overlay),
        )?;
        let ctx = Context {
            database_url: claimed.database_url.clone(),
            falkordb: Some(config),
            ..fixture.ctx.clone()
        };

        for run in ["first", "second"] {
            let output = run_locked(&ctx, Instant::now())
                .map_err(|error| anyhow::anyhow!("{run} claimed repair failed: {error:#}"))?;
            assert_eq!(
                (
                    output.mode,
                    output.graph_reconcile.skipped_reason.clone(),
                    output
                        .graph_reconcile
                        .backstop
                        .as_ref()
                        .and_then(|backstop| backstop.requeued_pins),
                    pin_flags(&mut fixture.conn, &overlay, "unparsed.rs")?,
                    pin_flags(&mut fixture.conn, &overlay, "blank.rs")?,
                    pin_flags(&mut fixture.conn, &overlay, "nameless.rs")?,
                ),
                (
                    RepairMode::Repair,
                    None,
                    Some(0),
                    (true, false),
                    (true, false),
                    (true, false)
                ),
                "the {run} claimed repair runs the pin requeue and requeues no pin whose version \
                 writes no edge"
            );
        }
        Ok(())
    }

    /// Repair's drift check of a registry project sees every synced version that writes a DEFINES
    /// or an IMPORTS edge. An import-only file whose IMPORTS copy is missing is reported and reset,
    /// like a file with symbols whose DEFINES copy is missing, even when its IMPORTS copy survives:
    /// a version that writes DEFINES edges is checked against them alone. An import-only file whose
    /// copy is present, symbol-free files whose only import row is unparsed or names an empty
    /// module, and a file whose only symbol has an empty name (all three kinds write no edge) are
    /// not reported and keep their projection flag.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_drift_reports_an_import_only_file_whose_copy_is_missing() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_import_drift")? else {
            return Ok(());
        };
        let mut fixture = PinFixture::new()?;
        let registry = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        import_only_version(
            &mut fixture,
            &registry,
            "imports_lost.rs",
            "hash-imports-lost",
        )?;
        import_only_version(
            &mut fixture,
            &registry,
            "imports_kept.rs",
            "hash-imports-kept",
        )?;
        project_version(
            &mut fixture.conn,
            &mut live.0,
            &registry,
            &registry,
            "imports_kept.rs",
            "hash-imports-kept",
        )?;
        let unparsed_module = format!("{UNPARSED_IMPORT_PREFIX}use broken::{{");
        symbol_free_version(
            &mut fixture,
            &registry,
            "unparsed.rs",
            "hash-unparsed",
            &unparsed_module,
        )?;
        symbol_free_version(&mut fixture, &registry, "blank.rs", "hash-blank", "")?;
        for (path, hash) in [("unparsed.rs", "hash-unparsed"), ("blank.rs", "hash-blank")] {
            project_version(
                &mut fixture.conn,
                &mut live.0,
                &registry,
                &registry,
                path,
                hash,
            )?;
        }
        fixture.version(&registry, "defines_lost.rs", "hash-defines-lost", "fn_lost")?;
        // A symbol version (one symbol, one kept import) whose DEFINES copy is lost while its
        // IMPORTS copy survives.
        fixture.version(&registry, "survivor.rs", "hash-survivor", "fn_survivor")?;
        project_version(
            &mut fixture.conn,
            &mut live.0,
            &registry,
            &registry,
            "survivor.rs",
            "hash-survivor",
        )?;
        live.0.query(
            "MATCH (:CodeFile {project: $project, path: $path})-[d:DEFINES]->() DELETE d",
            Some(path_params(&registry, "survivor.rs")),
        )?;
        // One symbol with an empty name and one import naming an empty module: the writer drops
        // both, so the projected version writes no edge.
        fixture.version(&registry, "nameless.rs", "hash-nameless", "")?;
        project_version(
            &mut fixture.conn,
            &mut live.0,
            &registry,
            &registry,
            "nameless.rs",
            "hash-nameless",
        )?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &registry)?;
        assert_eq!(
            [
                "imports_lost.rs",
                "imports_kept.rs",
                "unparsed.rs",
                "blank.rs",
                "defines_lost.rs",
                "survivor.rs",
                "nameless.rs",
            ]
            .iter()
            .map(|path| graph_hashes(&mut live.0, &registry, path))
            .collect::<anyhow::Result<Vec<_>>>()?,
            vec![
                BTreeSet::new(),
                set(&["hash-imports-kept"]),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                set(&["hash-survivor"]),
                BTreeSet::new(),
            ],
            "only the kept import-only file and the survivor's IMPORTS edge are in the graph \
             before the repair"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let principal =
            MaintenancePrincipal::issue(&mut fixture.conn, &owner_database_url, &registry, None)?;
        let ctx = Context {
            database_url: principal.database_url.clone(),
            project_id: registry.clone(),
            falkordb: Some(config),
            index_scope: ProjectIndexScope::Single,
            ..fixture.ctx.clone()
        };

        let output = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("repair failed: {error:#}"))?;

        assert_eq!(
            (output.mode, output.graph_reconcile.skipped_reason.clone()),
            (RepairMode::Repair, None),
            "repair takes its incremental branch and reads the graph: {output:?}"
        );
        assert_eq!(
            (
                output.marked_for_resync.graph_drift,
                sync_flags(
                    &mut fixture.conn,
                    &registry,
                    "imports_lost.rs",
                    "hash-imports-lost"
                )?,
                sync_flags(
                    &mut fixture.conn,
                    &registry,
                    "imports_kept.rs",
                    "hash-imports-kept"
                )?,
                sync_flags(&mut fixture.conn, &registry, "unparsed.rs", "hash-unparsed")?,
                sync_flags(&mut fixture.conn, &registry, "blank.rs", "hash-blank")?,
                sync_flags(
                    &mut fixture.conn,
                    &registry,
                    "defines_lost.rs",
                    "hash-defines-lost"
                )?,
                sync_flags(&mut fixture.conn, &registry, "survivor.rs", "hash-survivor")?,
                sync_flags(&mut fixture.conn, &registry, "nameless.rs", "hash-nameless")?,
            ),
            (
                3,
                (false, true),
                (true, false),
                (true, false),
                (true, false),
                (false, true),
                (false, true),
                (true, false),
            ),
            "drift reports the import-only file and both symbol files whose DEFINES copies are \
             missing, and neither the present copy nor the files that write no edge"
        );
        Ok(())
    }

    /// The content hashes of `path`'s `kind` edges (DEFINES or IMPORTS) in `project`'s namespace.
    fn edge_hashes(
        client: &mut GraphClient,
        project: &str,
        path: &str,
        kind: &str,
    ) -> anyhow::Result<BTreeSet<String>> {
        Ok(client
            .query(
                &format!(
                    "MATCH (:CodeFile {{project: $project, path: $path}})-[r:{kind}]->()
                     RETURN DISTINCT r.content_hash AS h"
                ),
                Some(path_params(project, path)),
            )?
            .iter()
            .filter_map(|row| row.get("h").and_then(serde_json::Value::as_str))
            .map(str::to_string)
            .collect())
    }

    /// `path`'s DEFINES and IMPORTS hashes in `project`'s namespace, in that order.
    fn copies_by_kind(
        client: &mut GraphClient,
        project: &str,
        path: &str,
    ) -> anyhow::Result<(BTreeSet<String>, BTreeSet<String>)> {
        Ok((
            edge_hashes(client, project, path, "DEFINES")?,
            edge_hashes(client, project, path, "IMPORTS")?,
        ))
    }

    /// Deletes `path`'s `kind` edges in `project`'s namespace, as a lost copy of that kind.
    fn lose_copy(
        client: &mut GraphClient,
        project: &str,
        path: &str,
        kind: &str,
    ) -> anyhow::Result<()> {
        client.query(
            &format!(
                "MATCH (:CodeFile {{project: $project, path: $path}})-[r:{kind}]->() DELETE r"
            ),
            Some(path_params(project, path)),
        )?;
        Ok(())
    }

    /// Records a version of `path` in `project` with one named symbol and no import, selected on
    /// this machine.
    fn symbols_only_version(
        fixture: &mut PinFixture,
        project: &str,
        path: &str,
        hash: &str,
    ) -> anyhow::Result<()> {
        fixture.version(
            project,
            path,
            hash,
            &format!("fn_{}", hash.replace('-', "_")),
        )?;
        fixture.conn.execute(
            "DELETE FROM code_imports
             WHERE project_id = $1 AND source_file = $2 AND content_hash = $3",
            &[&db::id_param(project)?, &path, &hash],
        )?;
        Ok(())
    }

    fn set_of(value: &str) -> BTreeSet<String> {
        set(&[value])
    }

    /// A version is checked against every edge kind it writes. A pinned version with a named
    /// symbol and a kept import whose DEFINES copy is lost while its IMPORTS copy survives is
    /// requeued by the first claimed repair, and once the pending-pin sync projects it again the
    /// second claimed repair requeues nothing. Healthy pins (both kinds, import-only and
    /// symbols-only, each with every copy it writes) are requeued by neither run.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_requeues_a_symbol_pin_whose_defines_copy_is_lost_once() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_defines_lost_pin")? else {
            return Ok(());
        };
        let worktree_path = format!(
            "/tmp/gcode-repair-defines-lost-{}",
            uuid::Uuid::new_v4().simple()
        );
        let mut fixture = PinFixture::with_overlay_id(path_overlay_id(&worktree_path))?;
        let overlay = fixture.ctx.project_id.clone();
        let parent = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        fixture.version(&parent, "both.rs", "hash-both", "fn_both")?;
        import_only_version(&mut fixture, &parent, "importer.rs", "hash-importer")?;
        symbols_only_version(&mut fixture, &parent, "symbols.rs", "hash-symbols")?;
        fixture.version(&parent, "defines_lost.rs", "hash-defines-lost", "fn_lost")?;
        for (path, hash) in [
            ("both.rs", "hash-both"),
            ("importer.rs", "hash-importer"),
            ("symbols.rs", "hash-symbols"),
            ("defines_lost.rs", "hash-defines-lost"),
        ] {
            fixture.pin(&parent, path, hash)?;
            project_pin(&mut fixture.conn, &mut live.0, &overlay, path)?;
        }
        lose_copy(&mut live.0, &overlay, "defines_lost.rs", "DEFINES")?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &overlay)?;
        let empty = BTreeSet::new();
        assert_eq!(
            ["both.rs", "importer.rs", "symbols.rs", "defines_lost.rs"]
                .iter()
                .map(|path| {
                    Ok((
                        copies_by_kind(&mut live.0, &overlay, path)?,
                        pin_flags(&mut fixture.conn, &overlay, path)?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
            vec![
                ((set_of("hash-both"), set_of("hash-both")), (true, false)),
                ((empty.clone(), set_of("hash-importer")), (true, false)),
                ((set_of("hash-symbols"), empty.clone()), (true, false)),
                ((empty.clone(), set_of("hash-defines-lost")), (true, false)),
            ],
            "every pin is projected; the healthy ones hold each kind they write, the lost one \
             only its IMPORTS copy"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let _worktree = RegisteredWorktree::register(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            &worktree_path,
        )?;
        let claimed = MaintenancePrincipal::issue(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            Some(&overlay),
        )?;
        let ctx = Context {
            database_url: claimed.database_url.clone(),
            falkordb: Some(config),
            ..fixture.ctx.clone()
        };
        let requeued = |output: &super::super::RepairOutput| {
            output
                .graph_reconcile
                .backstop
                .as_ref()
                .and_then(|backstop| backstop.requeued_pins)
        };

        let first = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("first claimed repair failed: {error:#}"))?;
        assert_eq!(
            (
                requeued(&first),
                pin_flags(&mut fixture.conn, &overlay, "defines_lost.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "both.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "importer.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "symbols.rs")?,
            ),
            (
                Some(1),
                (false, true),
                (true, false),
                (true, false),
                (true, false)
            ),
            "the first claimed repair requeues only the pin whose DEFINES copy is lost"
        );
        project_pin(&mut fixture.conn, &mut live.0, &overlay, "defines_lost.rs")?;
        let second = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("second claimed repair failed: {error:#}"))?;
        assert_eq!(
            (
                copies_by_kind(&mut live.0, &overlay, "defines_lost.rs")?,
                requeued(&second),
                pin_flags(&mut fixture.conn, &overlay, "defines_lost.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "both.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "importer.rs")?,
                pin_flags(&mut fixture.conn, &overlay, "symbols.rs")?,
            ),
            (
                (set_of("hash-defines-lost"), set_of("hash-defines-lost")),
                Some(0),
                (true, false),
                (true, false),
                (true, false),
                (true, false)
            ),
            "once both copies are back the second claimed repair requeues nothing"
        );
        Ok(())
    }

    /// Drift checks a version against every edge kind it writes. A registry file with a named
    /// symbol and a kept import whose IMPORTS copy is lost while its DEFINES copy survives is
    /// reported and reset by the first repair; once projected again the second repair reports
    /// nothing. Healthy files (both kinds, import-only and symbols-only, each with every copy it
    /// writes) are reported by neither run and keep their projection flag.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_drift_reports_a_symbol_file_whose_imports_copy_is_lost() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_imports_lost_drift")? else {
            return Ok(());
        };
        let mut fixture = PinFixture::new()?;
        let registry = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        fixture.version(&registry, "both.rs", "hash-both", "fn_both")?;
        import_only_version(&mut fixture, &registry, "importer.rs", "hash-importer")?;
        symbols_only_version(&mut fixture, &registry, "symbols.rs", "hash-symbols")?;
        fixture.version(&registry, "imports_lost.rs", "hash-imports-lost", "fn_lost")?;
        let versions = [
            ("both.rs", "hash-both"),
            ("importer.rs", "hash-importer"),
            ("symbols.rs", "hash-symbols"),
            ("imports_lost.rs", "hash-imports-lost"),
        ];
        for (path, hash) in versions {
            project_version(
                &mut fixture.conn,
                &mut live.0,
                &registry,
                &registry,
                path,
                hash,
            )?;
        }
        lose_copy(&mut live.0, &registry, "imports_lost.rs", "IMPORTS")?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &registry)?;
        let empty = BTreeSet::new();
        assert_eq!(
            versions
                .iter()
                .map(|(path, _)| copies_by_kind(&mut live.0, &registry, path))
                .collect::<anyhow::Result<Vec<_>>>()?,
            vec![
                (set_of("hash-both"), set_of("hash-both")),
                (empty.clone(), set_of("hash-importer")),
                (set_of("hash-symbols"), empty.clone()),
                (set_of("hash-imports-lost"), empty.clone()),
            ],
            "the healthy files hold each kind they write, the lost one only its DEFINES copy"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let principal =
            MaintenancePrincipal::issue(&mut fixture.conn, &owner_database_url, &registry, None)?;
        let ctx = Context {
            database_url: principal.database_url.clone(),
            project_id: registry.clone(),
            falkordb: Some(config),
            index_scope: ProjectIndexScope::Single,
            ..fixture.ctx.clone()
        };
        let flags = |conn: &mut postgres::Client| {
            versions
                .iter()
                .map(|(path, hash)| sync_flags(conn, &registry, path, hash))
                .collect::<anyhow::Result<Vec<_>>>()
        };

        let first = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("first repair failed: {error:#}"))?;
        assert_eq!(
            (
                first.mode,
                first.marked_for_resync.graph_drift,
                flags(&mut fixture.conn)?
            ),
            (
                RepairMode::Repair,
                1,
                vec![(true, false), (true, false), (true, false), (false, true)]
            ),
            "the first repair reports and resets only the file whose IMPORTS copy is lost"
        );
        project_version(
            &mut fixture.conn,
            &mut live.0,
            &registry,
            &registry,
            "imports_lost.rs",
            "hash-imports-lost",
        )?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &registry)?;
        let second = run_locked(&ctx, Instant::now())
            .map_err(|error| anyhow::anyhow!("second repair failed: {error:#}"))?;
        assert_eq!(
            (
                copies_by_kind(&mut live.0, &registry, "imports_lost.rs")?,
                second.marked_for_resync.graph_drift,
                flags(&mut fixture.conn)?
            ),
            (
                (set_of("hash-imports-lost"), set_of("hash-imports-lost")),
                0,
                vec![(true, false); 4]
            ),
            "once both copies are back the second repair reports nothing"
        );
        Ok(())
    }

    /// Replaces the import rows of `(project, path, hash)` with one row naming `module`.
    fn replace_imports(
        fixture: &mut PinFixture,
        project: &str,
        path: &str,
        hash: &str,
        module: &str,
    ) -> anyhow::Result<()> {
        fixture.conn.execute(
            "DELETE FROM code_imports
             WHERE project_id = $1 AND source_file = $2 AND content_hash = $3",
            &[&db::id_param(project)?, &path, &hash],
        )?;
        api::upsert_imports(
            &mut fixture.conn,
            project,
            path,
            hash,
            &[ImportRelation {
                file_path: path.to_string(),
                module_name: module.to_string(),
            }],
        )?;
        Ok(())
    }

    /// Records the versions whose hub rows hold both a symbol and an import while the writer
    /// keeps only one kind, selected on this machine, as `(path, hash)` with the hash of each.
    /// `defines_unparsed.rs` and `defines_blank.rs` have a named symbol whose only import is
    /// unparsed or names an empty module, so they write only DEFINES; `imports_nameless.rs` has a
    /// symbol with an empty name and a kept import, so it writes only IMPORTS.
    fn single_kind_versions(
        fixture: &mut PinFixture,
        project: &str,
    ) -> anyhow::Result<[(&'static str, &'static str); 3]> {
        let unparsed_module = format!("{UNPARSED_IMPORT_PREFIX}use broken::{{");
        for (path, hash, name, module) in [
            (
                "defines_unparsed.rs",
                "hash-defines-unparsed",
                "fn_unparsed",
                unparsed_module.as_str(),
            ),
            ("defines_blank.rs", "hash-defines-blank", "fn_blank", ""),
            (
                "imports_nameless.rs",
                "hash-imports-nameless",
                "",
                "kept_module",
            ),
        ] {
            fixture.version(project, path, hash, name)?;
            replace_imports(fixture, project, path, hash, module)?;
        }
        Ok([
            ("defines_unparsed.rs", "hash-defines-unparsed"),
            ("defines_blank.rs", "hash-defines-blank"),
            ("imports_nameless.rs", "hash-imports-nameless"),
        ])
    }

    /// The copies each single-kind version writes: DEFINES alone for the two named-symbol
    /// versions, IMPORTS alone for the nameless one.
    fn single_kind_copies(
        versions: &[(&str, &str); 3],
    ) -> Vec<(BTreeSet<String>, BTreeSet<String>)> {
        let [defines_unparsed, defines_blank, imports_nameless] = versions;
        vec![
            (set_of(defines_unparsed.1), BTreeSet::new()),
            (set_of(defines_blank.1), BTreeSet::new()),
            (BTreeSet::new(), set_of(imports_nameless.1)),
        ]
    }

    /// Healthy pins whose versions write a single edge kind although their hub rows hold both a
    /// symbol and an import: a named symbol whose only import is unparsed or names an empty module
    /// (DEFINES only) and a symbol with an empty name beside a kept import (IMPORTS only). Each
    /// holds every copy it writes, so neither of two consecutive claimed repairs requeues any.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_requeues_no_single_kind_pin_across_two_claimed_runs() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_single_kind_pin")? else {
            return Ok(());
        };
        let worktree_path = format!(
            "/tmp/gcode-repair-single-kind-{}",
            uuid::Uuid::new_v4().simple()
        );
        let mut fixture = PinFixture::with_overlay_id(path_overlay_id(&worktree_path))?;
        let overlay = fixture.ctx.project_id.clone();
        let parent = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        let versions = single_kind_versions(&mut fixture, &parent)?;
        for (path, hash) in versions {
            fixture.pin(&parent, path, hash)?;
            project_pin(&mut fixture.conn, &mut live.0, &overlay, path)?;
        }
        mark_projected_and_current(&mut fixture.conn, &machine_id, &overlay)?;
        let observed = |conn: &mut postgres::Client, client: &mut GraphClient| {
            versions
                .iter()
                .map(|(path, _)| {
                    Ok((
                        copies_by_kind(client, &overlay, path)?,
                        pin_flags(conn, &overlay, path)?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()
        };
        let healthy = single_kind_copies(&versions)
            .into_iter()
            .map(|copies| (copies, (true, false)))
            .collect::<Vec<_>>();
        assert_eq!(
            observed(&mut fixture.conn, &mut live.0)?,
            healthy,
            "every pin is projected and holds exactly the one kind its version writes"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let _worktree = RegisteredWorktree::register(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            &worktree_path,
        )?;
        let claimed = MaintenancePrincipal::issue(
            &mut fixture.conn,
            &owner_database_url,
            &parent,
            Some(&overlay),
        )?;
        let ctx = Context {
            database_url: claimed.database_url.clone(),
            falkordb: Some(config),
            ..fixture.ctx.clone()
        };

        for run in ["first", "second"] {
            let output = run_locked(&ctx, Instant::now())
                .map_err(|error| anyhow::anyhow!("{run} claimed repair failed: {error:#}"))?;
            assert_eq!(
                (
                    output.mode,
                    output.graph_reconcile.skipped_reason.clone(),
                    output
                        .graph_reconcile
                        .backstop
                        .as_ref()
                        .and_then(|backstop| backstop.requeued_pins),
                    observed(&mut fixture.conn, &mut live.0)?,
                ),
                (RepairMode::Repair, None, Some(0), healthy.clone()),
                "the {run} claimed repair runs the pin requeue and requeues no single-kind pin"
            );
        }
        Ok(())
    }

    /// Healthy registry files whose versions write a single edge kind although their hub rows
    /// hold both a symbol and an import: a named symbol whose only import is unparsed or names an
    /// empty module (DEFINES only) and a symbol with an empty name beside a kept import (IMPORTS
    /// only). Each holds every copy it writes, so neither of two consecutive repairs reports drift
    /// for any or resets its projection flag.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn repair_drift_reports_no_single_kind_file_across_two_runs() -> anyhow::Result<()> {
        let Some((config, mut live)) = live_graph("gcode_repair_single_kind_drift")? else {
            return Ok(());
        };
        let mut fixture = PinFixture::new()?;
        let registry = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        let versions = single_kind_versions(&mut fixture, &registry)?;
        for (path, hash) in versions {
            project_version(
                &mut fixture.conn,
                &mut live.0,
                &registry,
                &registry,
                path,
                hash,
            )?;
        }
        mark_projected_and_current(&mut fixture.conn, &machine_id, &registry)?;
        let copies = |client: &mut GraphClient| {
            versions
                .iter()
                .map(|(path, _)| copies_by_kind(client, &registry, path))
                .collect::<anyhow::Result<Vec<_>>>()
        };
        let flags = |conn: &mut postgres::Client| {
            versions
                .iter()
                .map(|(path, hash)| sync_flags(conn, &registry, path, hash))
                .collect::<anyhow::Result<Vec<_>>>()
        };
        let healthy = single_kind_copies(&versions);
        assert_eq!(
            copies(&mut live.0)?,
            healthy,
            "every file holds exactly the one kind its version writes"
        );
        let owner_database_url = fixture.ctx.database_url.clone();
        let principal =
            MaintenancePrincipal::issue(&mut fixture.conn, &owner_database_url, &registry, None)?;
        let ctx = Context {
            database_url: principal.database_url.clone(),
            project_id: registry.clone(),
            falkordb: Some(config),
            index_scope: ProjectIndexScope::Single,
            ..fixture.ctx.clone()
        };

        for run in ["first", "second"] {
            let output = run_locked(&ctx, Instant::now())
                .map_err(|error| anyhow::anyhow!("{run} repair failed: {error:#}"))?;
            assert_eq!(
                (
                    output.mode,
                    output.graph_reconcile.skipped_reason.clone(),
                    output.marked_for_resync.graph_drift,
                    flags(&mut fixture.conn)?,
                    copies(&mut live.0)?,
                ),
                (
                    RepairMode::Repair,
                    None,
                    0,
                    vec![(true, false); 3],
                    healthy.clone()
                ),
                "the {run} repair reads the graph and reports no single-kind file as drift"
            );
        }
        Ok(())
    }

    /// Named symbols each timed version holds, every one calling the next.
    const TIMED_SYMBOLS_PER_VERSION: usize = 30;
    /// Paths whose replaced version is stranded while their current version stays selected.
    const TIMED_REPLACED_PATHS: usize = 200;
    /// Paths whose selector is gone, each with two stranded versions.
    const TIMED_DELETED_PATHS: usize = 150;

    /// Records a version of `path` in `project` with [`TIMED_SYMBOLS_PER_VERSION`] named
    /// symbols, each calling the next, plus the fixture's one import, selected on this machine,
    /// and projects it into `project`'s namespace through the production reader and writer.
    fn seed_timed_version(
        fixture: &mut PinFixture,
        client: &mut GraphClient,
        project: &str,
        path: &str,
        hash: &str,
    ) -> anyhow::Result<()> {
        let first = fixture.version(project, path, hash, "fn_0")?;
        let symbols = (0..TIMED_SYMBOLS_PER_VERSION)
            .map(|index| {
                let name = format!("fn_{index}");
                Symbol {
                    id: Symbol::make_id(project, path, hash, &name, "function", index),
                    name: name.clone(),
                    qualified_name: name,
                    byte_start: index,
                    byte_end: index + 1,
                    line_start: index + 1,
                    line_end: index + 1,
                    ..first.clone()
                }
            })
            .collect::<Vec<_>>();
        api::upsert_symbols(&mut fixture.conn, &symbols)?;
        let calls = symbols
            .windows(2)
            .map(|pair| CallRelation {
                caller_symbol_id: pair[0].id.clone(),
                callee_symbol_id: Some(pair[1].id.clone()),
                callee_file_path: Some(path.to_string()),
                callee_file_content_hash: Some(hash.to_string()),
                callee_name: pair[1].name.clone(),
                callee_target_kind: CallTargetKind::Symbol,
                callee_external_module: None,
                file_path: path.to_string(),
                content_hash: hash.to_string(),
                line: pair[0].line_start,
            })
            .collect::<Vec<_>>();
        api::upsert_calls(&mut fixture.conn, project, path, hash, &calls)?;
        project_version(&mut fixture.conn, client, project, project, path, hash)
    }

    /// The `GRAPH.QUERY` and `GRAPH.RO_QUERY` calls the store has served since it started, read
    /// from `INFO commandstats` over a plain connection. The count is store-wide.
    fn store_graph_query_calls(config: &FalkorConfig) -> anyhow::Result<u64> {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};

        let stream = std::net::TcpStream::connect((config.host.as_str(), config.port))?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        let command = |args: &[&str]| {
            args.iter()
                .fold(format!("*{}\r\n", args.len()), |mut out, arg| {
                    out.push_str(&format!("${}\r\n{arg}\r\n", arg.len()));
                    out
                })
        };
        let mut line = String::new();
        if let Some(password) = config.password.as_deref() {
            writer.write_all(command(&["AUTH", password]).as_bytes())?;
            reader.read_line(&mut line)?;
            anyhow::ensure!(line.starts_with("+OK"), "AUTH was refused: {line:?}");
        }
        writer.write_all(command(&["INFO", "commandstats"]).as_bytes())?;
        line.clear();
        reader.read_line(&mut line)?;
        let length: usize = line
            .trim_end()
            .strip_prefix('$')
            .ok_or_else(|| anyhow::anyhow!("INFO returned no bulk string: {line:?}"))?
            .parse()?;
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        String::from_utf8(body)?
            .lines()
            .map(str::to_ascii_lowercase)
            .filter_map(|stat| {
                ["cmdstat_graph.query:", "cmdstat_graph.ro_query:"]
                    .iter()
                    .find_map(|prefix| stat.strip_prefix(prefix).map(str::to_string))
            })
            .map(|fields| {
                fields
                    .split(',')
                    .find_map(|field| field.strip_prefix("calls="))
                    .ok_or_else(|| anyhow::anyhow!("no call count in {fields:?}"))?
                    .parse::<u64>()
                    .map_err(anyhow::Error::from)
            })
            .sum()
    }

    /// Times one nightly repair pass whose backstop retires exactly its per-run limit of stranded
    /// registry versions: the replaced version of each of 200 selected paths, and both versions
    /// of each of 150 paths whose selector is gone. Every version is a real hub row projected by
    /// the production writer with 30 symbols in a call chain and one import. It prints the pass's
    /// wall time and the store's graph query count over the pass, and asserts only what the
    /// backstop already does: all 500 retired, none deferred, the selected versions kept.
    ///
    /// A measurement, not a gate: it is gated on `GCODE_BACKSTOP_TIMING` rather than
    /// `#[ignore]`d, so an ordinary run returns at once and only a timing run seeds and repairs.
    /// Run it alone against the isolated store:
    ///
    /// ```bash
    /// GCODE_BACKSTOP_TIMING=1 DATABASE_URL=<test hub> \
    ///   GOBBY_TEST_FALKOR_PASSWORD=<isolated store password> \
    ///   cargo nextest run -p gobby-code --no-capture \
    ///   -E 'test(backstop_pass_over_a_full_run_of_stranded_versions_timed)'
    /// ```
    ///
    /// The query count is store-wide, so it is exact only while nothing else uses the store.
    #[test]
    #[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
    #[serial_test::serial(serial_db)]
    fn backstop_pass_over_a_full_run_of_stranded_versions_timed() -> anyhow::Result<()> {
        if std::env::var_os("GCODE_BACKSTOP_TIMING").is_none() {
            return Ok(());
        }
        let Some((config, mut live)) = live_graph("gcode_repair_backstop_timed")? else {
            return Ok(());
        };
        let mut fixture = PinFixture::new()?;
        let registry = fixture.parent();
        let machine_id = fixture.ctx.machine_id.clone();
        let mut kept = BTreeSet::new();
        for index in 0..TIMED_REPLACED_PATHS {
            let path = format!("replaced_{index:03}.rs");
            for hash in ["hash-replaced", "hash-current"] {
                seed_timed_version(&mut fixture, &mut live.0, &registry, &path, hash)?;
            }
            kept.insert((path, "hash-current".to_string()));
        }
        let mut deleted = Vec::new();
        for index in 0..TIMED_DELETED_PATHS {
            let path = format!("deleted_{index:03}.rs");
            for hash in ["hash-first", "hash-second"] {
                seed_timed_version(&mut fixture, &mut live.0, &registry, &path, hash)?;
            }
            deleted.push(path);
        }
        fixture.conn.execute(
            "DELETE FROM code_indexed_file_states WHERE project_id = $1 AND file_path = ANY($2)",
            &[&db::id_param(&registry)?, &deleted],
        )?;
        mark_projected_and_current(&mut fixture.conn, &machine_id, &registry)?;
        let owner_database_url = fixture.ctx.database_url.clone();
        let principal =
            MaintenancePrincipal::issue(&mut fixture.conn, &owner_database_url, &registry, None)?;
        let ctx = Context {
            database_url: principal.database_url.clone(),
            project_id: registry.clone(),
            falkordb: Some(config.clone()),
            index_scope: ProjectIndexScope::Single,
            ..fixture.ctx.clone()
        };

        let queries_before = store_graph_query_calls(&config)?;
        let started = Instant::now();
        let output = run_locked(&ctx, started)
            .map_err(|error| anyhow::anyhow!("repair failed: {error:#}"))?;
        let elapsed = started.elapsed();
        let queries_after = store_graph_query_calls(&config)?;
        eprintln!(
            "backstop timing: {:.3} s wall, {} ms reported by repair, {} graph queries on the \
             store over the pass, summary {:?}",
            elapsed.as_secs_f64(),
            output.duration_ms,
            queries_after.saturating_sub(queries_before),
            output.graph_reconcile.backstop,
        );

        assert_eq!(
            (
                output.mode,
                output.graph_reconcile.skipped_reason.clone(),
                output
                    .graph_reconcile
                    .backstop
                    .as_ref()
                    .map(|backstop| (backstop.retired_versions, backstop.deferred_versions)),
            ),
            (RepairMode::Repair, None, Some((500, 0))),
            "the incremental repair retires exactly its limit of stranded versions: {output:?}"
        );
        let remaining = live
            .0
            .query(
                "MATCH (f:CodeFile {project: $project})-[r:DEFINES|IMPORTS]->()
                 RETURN DISTINCT f.path AS p, r.content_hash AS h",
                Some(HashMap::from([(
                    "project".to_string(),
                    format!("'{registry}'"),
                )])),
            )?
            .iter()
            .filter_map(|row| {
                Some((
                    row.get("p")?.as_str()?.to_string(),
                    row.get("h")?.as_str()?.to_string(),
                ))
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            remaining, kept,
            "only the selected version of each replaced path is left in the graph"
        );
        for path in &deleted {
            assert_eq!(
                path_node_count(&mut live.0, &registry, path)?,
                0,
                "no file node or symbol of deleted {path} is left in the graph"
            );
        }
        Ok(())
    }
}
