use super::*;
use std::path::PathBuf;
use std::time::Instant;

mod source_integrity_serial_db;

#[derive(Default)]
struct CollectingProgress {
    events: Vec<String>,
}

impl ProjectionProgressSink for CollectingProgress {
    fn start(&mut self, target: ProjectionTarget, total: usize) {
        self.events.push(format!("{target:?}:start:{total}"));
    }

    fn advance(&mut self, target: ProjectionTarget, file_path: &str) {
        self.events.push(format!("{target:?}:advance:{file_path}"));
    }

    fn finish(&mut self, target: ProjectionTarget) {
        self.events.push(format!("{target:?}:finish"));
    }
}

#[test]
fn bounded_phase_degrades_and_releases_when_worker_stalls() {
    let mut progress = CollectingProgress::default();
    let start = Instant::now();
    let reports = run_projection_phase_bounded(Duration::from_millis(100), &mut progress, |sink| {
        // Simulate a wedged backend: emit one heartbeat, then block
        // forever with no further progress. A live sender that never sends
        // keeps this receiver blocked indefinitely —
        // a truer stand-in for a wedged socket than a fixed sleep.
        sink.start(ProjectionTarget::Graph, 3);
        sink.advance(ProjectionTarget::Graph, "src/a.rs");
        let (_never_tx, never_rx) = mpsc::channel::<()>();
        let _ = never_rx.recv();
        Ok(ProjectionSyncReports {
            graph: ProjectionSyncReport::ok(3, 0),
            vector: ProjectionSyncReport::ok(0, 0),
        })
    })
    .expect("a stall returns degraded reports");
    let elapsed = start.elapsed();

    assert!(reports.graph.degraded);
    assert!(reports.vector.degraded);
    assert_eq!(
        reports
            .graph
            .error
            .as_ref()
            .map(|error| error.kind.as_str()),
        Some("projection_sync_timeout")
    );
    // The lock must be released promptly, long before the worker's 2s block.
    assert!(elapsed < Duration::from_secs(1), "elapsed {elapsed:?}");
    // The mid-flight target's progress bar was finished on timeout.
    assert!(progress.events.iter().any(|event| event == "Graph:finish"));
}

#[test]
fn bounded_phase_passes_through_successful_reports() {
    let mut progress = CollectingProgress::default();
    let reports = run_projection_phase_bounded(Duration::from_secs(5), &mut progress, |sink| {
        sink.start(ProjectionTarget::Vectors, 1);
        sink.advance(ProjectionTarget::Vectors, "src/a.rs");
        sink.finish(ProjectionTarget::Vectors);
        Ok(ProjectionSyncReports {
            graph: ProjectionSyncReport::ok(0, 0),
            vector: ProjectionSyncReport::ok(1, 4),
        })
    })
    .expect("a successful worker returns its reports");

    assert!(!reports.vector.degraded);
    assert_eq!(reports.vector.status, ProjectionStatus::Ok);
    assert_eq!(reports.vector.synced_files, 1);
    assert_eq!(reports.vector.synced_symbols, 4);
    assert_eq!(
        progress.events,
        vec![
            "Vectors:start:1",
            "Vectors:advance:src/a.rs",
            "Vectors:finish"
        ]
    );
}

#[test]
fn bounded_phase_does_not_time_out_while_progress_continues() {
    let (ack_tx, ack_rx) = mpsc::channel::<()>();
    let mut progress = AckingProgress {
        inner: CollectingProgress::default(),
        ack: ack_tx,
    };
    // The worker advances only after the caller has relayed its previous
    // event, so every gap between events is bounded by relay work and the
    // phase must run to completion without a stall.
    let reports =
        run_projection_phase_bounded(Duration::from_secs(5), &mut progress, move |sink| {
            sink.start(ProjectionTarget::Graph, 8);
            for i in 0..8 {
                sink.advance(ProjectionTarget::Graph, &format!("src/f{i}.rs"));
                ack_rx.recv().expect("caller relayed the advance");
            }
            sink.finish(ProjectionTarget::Graph);
            Ok(ProjectionSyncReports {
                graph: ProjectionSyncReport::ok(8, 16),
                vector: ProjectionSyncReport::ok(0, 0),
            })
        })
        .expect("a worker making progress returns its reports");

    assert!(
        !reports.graph.degraded,
        "steady progress must not be treated as a stall"
    );
    assert_eq!(reports.graph.synced_files, 8);
    assert_eq!(progress.inner.events.len(), 10, "start, 8 advances, finish");
}

/// Relays to [`CollectingProgress`] and acknowledges each advance to the
/// worker that emitted it.
struct AckingProgress {
    inner: CollectingProgress,
    ack: mpsc::Sender<()>,
}

impl ProjectionProgressSink for AckingProgress {
    fn start(&mut self, target: ProjectionTarget, total: usize) {
        self.inner.start(target, total);
    }

    fn advance(&mut self, target: ProjectionTarget, file_path: &str) {
        self.inner.advance(target, file_path);
        self.ack.send(()).expect("worker awaits the ack");
    }

    fn finish(&mut self, target: ProjectionTarget) {
        self.inner.finish(target);
    }
}

#[test]
fn bounded_phase_degrades_when_worker_panics() {
    let mut progress = CollectingProgress::default();
    let reports = run_projection_phase_bounded(Duration::from_secs(5), &mut progress, |_sink| {
        panic!("simulated projection backend panic")
    })
    .expect("a panicking worker returns degraded reports");

    assert!(reports.graph.degraded);
    assert!(reports.vector.degraded);
    assert_eq!(
        reports
            .graph
            .error
            .as_ref()
            .map(|error| error.kind.as_str()),
        Some("projection_sync_worker_lost")
    );
}

fn test_context() -> Context {
    Context {
        database_url: "postgresql://localhost/nonexistent".to_string(),
        project_root: PathBuf::from("/nonexistent"),
        project_id: "project-1".to_string(),
        quiet: true,
        falkordb: None,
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

#[test]
fn sync_state_continues_after_projection_errors() {
    let files = vec![
        "src/ok.rs".to_string(),
        "src/fail.rs".to_string(),
        "src/next.rs".to_string(),
    ];
    #[derive(Default)]
    struct State {
        synced: Vec<String>,
    }
    let mut state = State::default();

    let report = sync_files_with_state(
        &test_context(),
        &files,
        &mut state,
        |state, file_path| {
            state.synced.push(file_path.to_string());
            if file_path == "src/fail.rs" {
                anyhow::bail!("projection write failed");
            }
            Ok(ProjectionFileSyncOutcome::Synced { symbols: 3 })
        },
        ProjectionTarget::Vectors,
        None,
    );

    assert_eq!(
        state.synced,
        vec!["src/ok.rs", "src/fail.rs", "src/next.rs"]
    );
    assert_eq!(report.status, ProjectionStatus::Degraded);
    assert_eq!(report.synced_files, 2);
    assert_eq!(report.synced_symbols, 6);
    assert_eq!(report.skipped_files, 0);
    assert_eq!(report.failed_files, 1);
    assert!(report.degraded);
    assert_eq!(
        report.error.as_ref().map(|error| error.kind.as_str()),
        Some("sync_failed")
    );
}

#[test]
fn sync_state_treats_missing_indexed_file_as_non_degraded_skip() {
    let files = vec!["src/missing.rs".to_string(), "src/ok.rs".to_string()];
    #[derive(Default)]
    struct State {
        synced: Vec<String>,
    }
    let mut state = State::default();

    let report = sync_files_with_state(
        &test_context(),
        &files,
        &mut state,
        |state, file_path| {
            state.synced.push(file_path.to_string());
            if file_path == "src/missing.rs" {
                return Ok(ProjectionFileSyncOutcome::SkippedMissingIndexedFile);
            }
            Ok(ProjectionFileSyncOutcome::Synced { symbols: 2 })
        },
        ProjectionTarget::Vectors,
        None,
    );

    assert_eq!(state.synced, vec!["src/missing.rs", "src/ok.rs"]);
    assert_eq!(report.status, ProjectionStatus::Ok);
    assert_eq!(report.synced_files, 1);
    assert_eq!(report.synced_symbols, 2);
    assert_eq!(report.skipped_files, 1);
    assert_eq!(report.failed_files, 0);
    assert!(!report.degraded);
    assert!(report.error.is_none());
}

#[test]
fn sync_state_reports_projection_progress_for_each_file() {
    let files = vec!["src/one.rs".to_string(), "src/two.rs".to_string()];
    #[derive(Default)]
    struct State;
    let mut state = State;
    #[derive(Default)]
    struct RecordingProgress {
        events: Vec<String>,
    }
    impl ProjectionProgressSink for RecordingProgress {
        fn start(&mut self, target: ProjectionTarget, total: usize) {
            self.events.push(format!("{target:?}:start:{total}"));
        }

        fn advance(&mut self, target: ProjectionTarget, file_path: &str) {
            self.events.push(format!("{target:?}:advance:{file_path}"));
        }

        fn finish(&mut self, target: ProjectionTarget) {
            self.events.push(format!("{target:?}:finish"));
        }
    }
    let mut progress = RecordingProgress::default();

    let report = sync_files_with_state(
        &test_context(),
        &files,
        &mut state,
        |_state, _file_path| Ok(ProjectionFileSyncOutcome::Synced { symbols: 1 }),
        ProjectionTarget::Graph,
        Some(&mut progress),
    );

    assert_eq!(report.status, ProjectionStatus::Ok);
    assert_eq!(
        progress.events,
        vec![
            "Graph:start:2",
            "Graph:advance:src/one.rs",
            "Graph:advance:src/two.rs",
            "Graph:finish"
        ]
    );
}

#[test]
fn sync_state_empty_files_does_not_start_progress() {
    let files: Vec<String> = Vec::new();
    #[derive(Default)]
    struct State;
    let mut state = State;
    #[derive(Default)]
    struct RecordingProgress {
        events: Vec<String>,
    }
    impl ProjectionProgressSink for RecordingProgress {
        fn start(&mut self, target: ProjectionTarget, total: usize) {
            self.events.push(format!("{target:?}:start:{total}"));
        }

        fn advance(&mut self, target: ProjectionTarget, file_path: &str) {
            self.events.push(format!("{target:?}:advance:{file_path}"));
        }

        fn finish(&mut self, target: ProjectionTarget) {
            self.events.push(format!("{target:?}:finish"));
        }
    }
    let mut progress = RecordingProgress::default();

    let report = sync_files_with_state(
        &test_context(),
        &files,
        &mut state,
        |_state, _file_path| Ok(ProjectionFileSyncOutcome::Synced { symbols: 1 }),
        ProjectionTarget::Graph,
        Some(&mut progress),
    );

    assert_eq!(report.status, ProjectionStatus::Ok);
    assert!(progress.events.is_empty());
}

pub(crate) mod serial_db {
    use super::*;
    use crate::config::{CodeVectorSettings, EmbeddingConfig, QdrantConfig};
    use crate::index::api;
    use crate::models::{IndexedFile, IndexedProject, Symbol};
    use crate::vector::code_symbols::tests::{accept_with_timeout, read_http_request};
    use serde_json::{Value, json};
    use std::io::Write as _;
    use std::net::{TcpListener, TcpStream};
    use std::time::{SystemTime, UNIX_EPOCH};

    mod pin_events;

    pub(crate) const FILE: &str = "src/lib.rs";

    /// Indexed bytes of version `label`. A seeded version's hash is the hash of these bytes.
    pub(crate) fn version_source(label: &str) -> String {
        format!("fn run() {{ {label}(); }}\n")
    }

    pub(crate) fn version_hash(label: &str) -> String {
        gobby_core::indexing::content_hash(version_source(label).as_bytes())
    }

    /// Project root whose `FILE` holds the indexed bytes of version `label`.
    pub(crate) fn version_root(label: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("version root");
        std::fs::create_dir(root.path().join("src")).expect("version source directory");
        std::fs::write(root.path().join(FILE), version_source(label)).expect("version source");
        root
    }

    pub(crate) fn pinned_fixture(
        conn: &mut postgres::Client,
        database_url: &str,
    ) -> (
        Context,
        String,
        ProjectCleanup,
        ProjectCleanup,
        tempfile::TempDir,
    ) {
        let source = unique_project_id();
        let overlay = unique_project_id();
        let hash_h = version_hash("h");
        let hash_k = version_hash("k");
        let root = version_root("h");
        let source_cleanup = ProjectCleanup::new(conn, database_url, &source);
        let overlay_cleanup = ProjectCleanup::new(conn, database_url, &overlay);
        seed_version(conn, &source, &hash_h, true);
        seed_version(conn, &source, &hash_k, false);
        conn.execute(
            "INSERT INTO code_overlay_pins
             (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &db::id_param(&gobby_core::machine::read_local_machine_id().expect("machine"))
                    .expect("machine UUID"),
                &db::id_param(&overlay).expect("overlay UUID"),
                &FILE,
                &db::id_param(&source).expect("source UUID"),
                &hash_h,
            ],
        )
        .expect("pin retained version");
        let ctx = Context {
            database_url: database_url.to_string(),
            project_id: overlay.clone(),
            project_root: root.path().to_path_buf(),
            index_scope: crate::config::ProjectIndexScope::Overlay {
                overlay_project_id: overlay.clone(),
                overlay_root: PathBuf::from(format!("/tmp/{overlay}")),
                parent_project_id: source.clone(),
                parent_root: PathBuf::from(format!("/tmp/{source}")),
            },
            ..test_context()
        };
        (ctx, source, source_cleanup, overlay_cleanup, root)
    }

    /// Direct-route lifecycle over the fixture's mock Qdrant and embedding service.
    fn direct_vector_lifecycle(ctx: &Context) -> CodeSymbolVectorLifecycle {
        CodeSymbolVectorLifecycle::new(
            ctx.project_id.clone(),
            ctx.qdrant.clone().expect("qdrant config"),
            ctx.embedding.clone().expect("embedding config"),
            ctx.code_vectors.clone(),
        )
        .expect("vector lifecycle")
        .with_project_root(ctx.project_root.clone())
    }

    /// Serves the pinned overlay's Qdrant and embedding requests. `scroll_points` is the
    /// overlay collection every scroll returns.
    fn pinned_vector_service(
        ctx: &mut Context,
        scroll_points: Value,
        on_upsert: impl FnOnce() + Send + 'static,
    ) -> thread::JoinHandle<Vec<String>> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind pinned vector service");
        listener.set_nonblocking(true).expect("nonblocking service");
        let url = format!("http://{}", listener.local_addr().expect("service address"));
        ctx.qdrant = Some(QdrantConfig {
            url: Some(url.clone()),
            api_key: None,
        });
        ctx.embedding = Some(EmbeddingConfig {
            api_base: format!("{url}/v1"),
            model: "embed-small".to_string(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        });
        ctx.code_vectors = CodeVectorSettings::with_vector_dim(Some(3));
        thread::spawn(move || {
            let mut hook = Some(on_upsert);
            let mut requests: Vec<String> = Vec::new();
            let mut pruned = false;
            while !pruned {
                // Silence after the upsert ends the exchange: a superseded attempt sends no count.
                let upserted = requests.iter().any(|request| request.starts_with("PUT "));
                let timeout = Duration::from_secs(if upserted { 2 } else { 5 });
                let Ok(mut stream) = accept_with_timeout(&listener, timeout) else {
                    assert!(upserted, "pinned projection request before the upsert");
                    break;
                };
                let request = read_http_request(&mut stream);
                let line = request.lines().next().unwrap_or_default();
                let response = if line.starts_with("GET ") {
                    json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}})
                } else if line.starts_with("PUT ") && line.contains("/points") {
                    if let Some(on_upsert) = hook.take() {
                        on_upsert();
                    }
                    json!({"result": {"operation_id": 1, "status": "completed"}, "status": "ok"})
                } else if line.starts_with("POST ") && line.contains("/points/count") {
                    // The sync prunes stale points after its upsert; this count ends the exchange.
                    pruned = true;
                    json!({"result": {"count": 0}})
                } else if line.starts_with("POST ") && line.contains("/points/scroll") {
                    // The overlay repair scrolls its collection for the points it holds.
                    json!({"result": {"points": scroll_points, "next_page_offset": null}})
                } else if line.starts_with("POST ") && !line.contains("/collections") {
                    json!({"data": [{"index": 0, "embedding": [0.1, 0.2, 0.3]}]})
                } else {
                    panic!("unexpected pinned projection request: {line}");
                };
                requests.push(request);
                respond(&mut stream, response);
            }
            requests
        })
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn repair_reembeds_projected_pin_whose_overlay_points_are_missing() {
        let database_url = crate::test_env::postgres_test_database_url("pinned vector repair");
        let mut conn = db::connect_readwrite(&database_url).expect("connect");
        let (mut ctx, _source, _source_cleanup, _overlay_cleanup, _root) =
            pinned_fixture(&mut conn, &database_url);
        // The overlay recorded the pin as projected, but its collection holds no point for it.
        conn.execute(
            "UPDATE code_overlay_pins SET vector_projected = true WHERE overlay_project_id = $1",
            &[&db::id_param(&ctx.project_id).expect("overlay UUID")],
        )
        .expect("mark the pin projected");
        let server = pinned_vector_service(&mut ctx, json!([]), || {});

        let repaired = crate::commands::vector::reconcile::repair_missing_pins(&ctx, None, || {
            Ok(direct_vector_lifecycle(&ctx))
        });
        let requests = server.join().expect("pinned projection service");

        assert!(repaired.is_ok(), "the repair completes: {repaired:?}");
        assert!(
            requests
                .iter()
                .any(|request| request.starts_with("POST ") && request.contains("/points/scroll")),
            "the repair scrolls the overlay collection for its points"
        );
        assert!(
            requests
                .iter()
                .any(|request| request.starts_with("PUT ") && request.contains("/points")),
            "the missing pin vector is re-embedded without manual action"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("/points/delete")),
            "a pin repair never deletes"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn repair_reprojects_projected_pin_holding_a_stale_overlay_point() {
        let database_url = crate::test_env::postgres_test_database_url("pinned vector repair");
        let hash_h = version_hash("h");
        let mut conn = db::connect_readwrite(&database_url).expect("connect");
        let (mut ctx, source, _source_cleanup, _overlay_cleanup, _root) =
            pinned_fixture(&mut conn, &database_url);
        conn.execute(
            "UPDATE code_overlay_pins SET vector_projected = true WHERE overlay_project_id = $1",
            &[&db::id_param(&ctx.project_id).expect("overlay UUID")],
        )
        .expect("mark the pin projected");
        // The overlay holds the pinned symbol's point and a point the pinned version does
        // not name, as a prune that failed after the fence leaves behind.
        let pinned_symbol = Symbol::make_id(&source, FILE, hash_h.as_str(), "run", "function", 0);
        let server = pinned_vector_service(
            &mut ctx,
            json!([
                {"id": pinned_symbol, "payload": {"file_path": FILE}},
                {"id": "stale-point", "payload": {"file_path": FILE}},
            ]),
            || {},
        );

        let repaired = crate::commands::vector::reconcile::repair_missing_pins(&ctx, None, || {
            Ok(direct_vector_lifecycle(&ctx))
        });
        let requests = server.join().expect("pinned projection service");

        assert!(repaired.is_ok(), "the repair completes: {repaired:?}");
        assert!(
            requests.iter().any(|request| request.starts_with("PUT ")),
            "the stale pin is re-projected"
        );
        assert!(
            requests
                .iter()
                .any(|request| request.contains("/points/count")),
            "the re-projection prunes the stale point"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn inventory_keeps_points_of_projected_pins_out_of_the_orphans() {
        use crate::vector::code_symbols::tests::spawn_http_responses;

        let database_url = crate::test_env::postgres_test_database_url("pinned vector inventory");
        let hash_h = version_hash("h");
        let mut conn = db::connect_readwrite(&database_url).expect("connect");
        let (mut ctx, source, _source_cleanup, _overlay_cleanup, _root) =
            pinned_fixture(&mut conn, &database_url);
        // The overlay's point for the pinned source symbol belongs to the pin, not the overlay.
        let pinned_symbol = Symbol::make_id(&source, FILE, hash_h.as_str(), "run", "function", 0);
        let (qdrant_url, qdrant) = spawn_http_responses(vec![(
            200,
            json!({"result": {"points": [{
                "id": pinned_symbol,
                "payload": {
                    "project_id": ctx.project_id,
                    "file_path": FILE,
                    "name": "run",
                    "kind": "function",
                    "byte_start": 0,
                },
            }], "next_page_offset": null}}),
        )]);
        ctx.qdrant = Some(QdrantConfig {
            url: Some(qdrant_url),
            api_key: None,
        });

        let inventory = crate::commands::vector::reconcile::inventory(&ctx).expect("inventory");
        qdrant.join().expect("qdrant requests");

        assert!(
            inventory
                .orphans
                .values()
                .all(|ids| !ids.contains(&pinned_symbol)),
            "a projected pin's point is not an orphan of the overlay"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn sync_deletes_points_of_symbols_a_reindex_removed() {
        let database_url = crate::test_env::postgres_test_database_url("projection sync tests");
        let hash_h = version_hash("h");
        let root = version_root("h");
        let mut conn = db::connect_readwrite(&database_url).expect("connect");
        let project_id = unique_project_id();
        let _cleanup = ProjectCleanup::new(&mut conn, &database_url, &project_id);
        seed_version(&mut conn, &project_id, hash_h.as_str(), true);
        let current = Symbol::make_id(&project_id, FILE, hash_h.as_str(), "run", "function", 0);

        // The collection still holds a point for a symbol the re-index removed. Its count
        // is one, so the sync must delete everything in the file outside the current keep set.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        listener
            .set_nonblocking(true)
            .expect("set test server nonblocking");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            while let Ok(mut stream) = accept_with_timeout(&listener, Duration::from_secs(5)) {
                let request = read_http_request(&mut stream);
                let line = request.lines().next().unwrap_or_default().to_string();
                let response = if line.starts_with("GET ") {
                    json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}})
                } else if line.contains("/points/count") {
                    json!({"result": {"count": 1}})
                } else if line.contains("/points/delete") {
                    json!({"result": {"operation_id": 2, "status": "completed"}, "status": "ok"})
                } else if line.starts_with("PUT ") {
                    json!({"result": {"operation_id": 1, "status": "completed"}, "status": "ok"})
                } else {
                    json!({"data": [{"index": 0, "embedding": [0.1, 0.2, 0.3]}]})
                };
                let finished = line.contains("/points/delete");
                requests.push(request);
                respond(&mut stream, response);
                if finished {
                    break;
                }
            }
            requests
        });

        let ctx = Context {
            database_url: database_url.clone(),
            project_id: project_id.clone(),
            project_root: root.path().to_path_buf(),
            ..test_context()
        };
        let lifecycle = CodeSymbolVectorLifecycle::new(
            project_id.clone(),
            QdrantConfig {
                url: Some(url.clone()),
                api_key: None,
            },
            EmbeddingConfig {
                api_base: format!("{url}/v1"),
                model: "embed-small".to_string(),
                api_key: None,
                query_prefix: None,
                timeout_seconds: 10,
            },
            CodeVectorSettings::with_vector_dim(Some(3)),
        )
        .expect("lifecycle")
        .with_project_root(ctx.project_root.clone());
        let mut state = VectorProjectionState {
            ctx: &ctx,
            conn,
            lifecycle,
        };

        let outcome = state.sync_file(FILE).expect("sync removed symbol");
        let requests = server.join().expect("qdrant requests");

        assert_eq!(outcome, ProjectionFileSyncOutcome::Synced { symbols: 1 });
        let delete = requests
            .iter()
            .find(|request| request.contains("/points/delete"))
            .expect("the sync deletes the vanished points");
        assert!(
            delete.contains(&format!(r#""must_not":[{{"has_id":["{current}"]}}]"#)),
            "the delete keeps only the current symbol's point"
        );
        assert!(
            delete.contains(&format!(r#""value":"{FILE}""#)),
            "the delete is scoped to the synced file"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn reproject_only_moved_pinned_paths() {
        let database_url = crate::test_env::postgres_test_database_url("pinned vector recovery");
        let hash_h = version_hash("h");
        let hash_k = version_hash("k");
        let mut conn = db::connect_readwrite(&database_url).expect("connect");
        let (mut ctx, source, _source_cleanup, _overlay_cleanup, _root) =
            pinned_fixture(&mut conn, &database_url);
        let server = pinned_vector_service(&mut ctx, json!([]), || {});
        let lifecycle = direct_vector_lifecycle(&ctx);
        let mut state = VectorProjectionState {
            ctx: &ctx,
            conn,
            lifecycle,
        };

        let mut check = db::connect_readwrite(&database_url).expect("check connection");
        let baseline = [
            vector_flags(&mut check, &source, hash_h.as_str()),
            vector_flags(&mut check, &source, hash_k.as_str()),
        ];
        assert_eq!(
            baseline,
            [(false, true); 2],
            "fixture source attempts unstamped"
        );

        let outcome = state.sync_file(FILE).expect("sync pinned path");

        assert_eq!(outcome, ProjectionFileSyncOutcome::Synced { symbols: 1 });
        let requests = server.join().expect("pinned service");
        let upsert = requests
            .iter()
            .find(|request| request.starts_with("PUT "))
            .expect("pinned symbols were upserted");
        let collection = code_symbols::collection_name(
            crate::config::CODE_SYMBOL_COLLECTION_PREFIX,
            &ctx.project_id,
        )
        .expect("child collection name");
        assert!(
            upsert
                .lines()
                .next()
                .expect("request line")
                .contains(&collection)
        );
        let body: Value = serde_json::from_str(upsert.split_once("\r\n\r\n").expect("HTTP body").1)
            .expect("upsert JSON");
        assert_eq!(
            body["points"][0]["id"],
            Symbol::make_id(&source, FILE, hash_h.as_str(), "run", "function", 0)
        );
        assert_eq!(body["points"][0]["payload"]["file_path"], FILE);
        let projected: bool = check
            .query_one(
                "SELECT vector_projected FROM code_overlay_pins
             WHERE overlay_project_id = $1 AND file_path = $2",
                &[&db::id_param(&ctx.project_id).expect("overlay UUID"), &FILE],
            )
            .expect("pin flag")
            .get(0);
        assert!(projected);
        assert_eq!(
            [
                vector_flags(&mut check, &source, hash_h.as_str()),
                vector_flags(&mut check, &source, hash_k.as_str()),
            ],
            baseline,
            "pinned recovery must leave source flags unchanged"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn stale_pinned_completion_is_discarded() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        for change in ["repin", "owned", "tombstone", "purge"] {
            let hash_h = version_hash("h");
            let hash_k = version_hash("k");
            let database_url =
                crate::test_env::postgres_test_database_url("pinned completion fence");
            let mut conn = db::connect_readwrite(&database_url).expect("connect");
            let (mut ctx, source, _source_cleanup, _overlay_cleanup, _root) =
                pinned_fixture(&mut conn, &database_url);
            let reached = Arc::new(AtomicBool::new(false));
            let server =
                {
                    let reached = Arc::clone(&reached);
                    let database_url = database_url.clone();
                    let overlay = ctx.project_id.clone();
                    let hash_k = hash_k.clone();
                    pinned_vector_service(&mut ctx, json!([]), move || {
                        reached.store(true, Ordering::SeqCst);
                        let mut writer = db::connect_readwrite(&database_url).expect("writer");
                        let overlay_uuid = db::id_param(&overlay).expect("overlay UUID");
                        match change {
                            "repin" => {
                                writer
                                    .execute(
                                        "UPDATE code_overlay_pins SET content_hash = $2,
                             vector_projected = false, vector_attempted_at = NULL
                             WHERE overlay_project_id = $1",
                                        &[&overlay_uuid, &hash_k],
                                    )
                                    .expect("repin");
                            }
                            "purge" => {
                                writer.execute(
                            "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1",
                            &[&overlay_uuid],
                        ).expect("purge pin");
                            }
                            _ => {
                                seed_version(&mut writer, &overlay, "child-version", false);
                                if change == "tombstone" {
                                    writer.execute(
                                    "UPDATE code_indexed_files SET language = '__gcode_deleted__'
                                     WHERE project_id = $1", &[&overlay_uuid],
                                ).expect("tombstone shadow");
                                }
                            }
                        }
                    })
                };
            let lifecycle = direct_vector_lifecycle(&ctx);
            let mut state = VectorProjectionState {
                ctx: &ctx,
                conn,
                lifecycle,
            };

            let mut check = db::connect_readwrite(&database_url).expect("check connection");
            let baseline = [
                vector_flags(&mut check, &source, hash_h.as_str()),
                vector_flags(&mut check, &source, hash_k.as_str()),
            ];
            assert_eq!(
                baseline,
                [(false, true); 2],
                "fixture source attempts unstamped"
            );
            let outcome = state.sync_file(FILE).expect("sync races with pin change");

            assert!(
                reached.load(Ordering::SeqCst),
                "{change}: upsert must precede the fence"
            );
            let requests = server.join().expect("pinned service");
            assert!(
                requests.iter().all(|request| {
                    !request.contains("/points/count") && !request.contains("/points/delete")
                }),
                "{change}: a superseded attempt issues no count or delete"
            );
            assert_eq!(
                outcome,
                ProjectionFileSyncOutcome::SkippedMissingIndexedFile,
                "{change}"
            );
            let pin = check
                .query_opt(
                    "SELECT vector_projected FROM code_overlay_pins
                 WHERE overlay_project_id = $1 AND file_path = $2",
                    &[&db::id_param(&ctx.project_id).expect("overlay UUID"), &FILE],
                )
                .expect("read current pin");
            assert!(
                !pin.is_some_and(|row| row.get::<_, bool>(0)),
                "{change}: late completion"
            );
            assert_eq!(
                [
                    vector_flags(&mut check, &source, hash_h.as_str()),
                    vector_flags(&mut check, &source, hash_k.as_str()),
                ],
                baseline,
                "{change}"
            );
        }
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn vector_sync_file_skips_when_state_moves_during_upsert() {
        let database_url = crate::test_env::postgres_test_database_url("projection sync tests");
        let hash_h = version_hash("h");
        let hash_k = version_hash("k");
        let root = version_root("h");
        let mut conn = db::connect_readwrite(&database_url).expect("connect");
        let project_id = unique_project_id();
        let _cleanup = ProjectCleanup::new(&mut conn, &database_url, &project_id);
        seed_version(&mut conn, &project_id, hash_h.as_str(), true);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        listener
            .set_nonblocking(true)
            .expect("set test server nonblocking");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let server = {
            let database_url = database_url.clone();
            let project_id = project_id.clone();
            let hash_k = hash_k.clone();
            thread::spawn(move || {
                serve_until_upsert(&listener, || {
                    let mut writer = db::connect_readwrite(&database_url).expect("writer");
                    seed_version(&mut writer, &project_id, hash_k.as_str(), false);
                })
            })
        };

        let ctx = Context {
            database_url: database_url.clone(),
            project_id: project_id.clone(),
            project_root: root.path().to_path_buf(),
            ..test_context()
        };
        let lifecycle = CodeSymbolVectorLifecycle::new(
            project_id.clone(),
            QdrantConfig {
                url: Some(url.clone()),
                api_key: None,
            },
            EmbeddingConfig {
                api_base: format!("{url}/v1"),
                model: "embed-small".to_string(),
                api_key: None,
                query_prefix: None,
                timeout_seconds: 10,
            },
            CodeVectorSettings::with_vector_dim(Some(3)),
        )
        .expect("lifecycle")
        .with_project_root(root.path().to_path_buf());
        let mut state = VectorProjectionState {
            ctx: &ctx,
            conn,
            lifecycle,
        };

        let outcome = state.sync_file(FILE).expect("sync file");
        let requests = server.join().expect("test server");

        assert!(
            requests.iter().any(|line| line.contains("/points")),
            "the upsert ran: {requests:?}"
        );
        assert_eq!(
            outcome,
            ProjectionFileSyncOutcome::SkippedMissingIndexedFile
        );
        let mut check = db::connect_readwrite(&database_url).expect("connect");
        assert_eq!(
            vector_flags(&mut check, &project_id, hash_k.as_str()),
            (false, true),
            "the new current version stays pending with no attempt"
        );
        assert!(
            !vector_flags(&mut check, &project_id, hash_h.as_str()).0,
            "the superseded version is not marked synced"
        );
    }

    /// Answers the lifecycle's Qdrant and embedding requests. It runs `on_upsert` before
    /// answering the upsert, then answers the prune count that follows the upsert and
    /// stops. Returns each request line.
    fn serve_until_upsert(listener: &TcpListener, on_upsert: impl FnOnce()) -> Vec<String> {
        let mut on_upsert = Some(on_upsert);
        let mut lines = Vec::new();
        let mut pruned = false;
        while !pruned {
            let mut stream =
                accept_with_timeout(listener, Duration::from_secs(5)).expect("accept request");
            let request = read_http_request(&mut stream);
            let line = request.lines().next().unwrap_or_default().to_string();
            lines.push(line.clone());
            if line.starts_with("GET ") {
                respond(
                    &mut stream,
                    json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}),
                );
            } else if line.starts_with("PUT ") && line.contains("/points") {
                if let Some(hook) = on_upsert.take() {
                    hook();
                }
                respond(
                    &mut stream,
                    json!({"result": {"operation_id": 1, "status": "completed"}, "status": "ok"}),
                );
            } else if line.starts_with("POST ") && line.contains("/points/count") {
                pruned = true;
                respond(&mut stream, json!({"result": {"count": 0}}));
            } else if line.starts_with("POST ") && !line.contains("/collections") {
                respond(
                    &mut stream,
                    json!({"data": [{"index": 0, "embedding": [0.1, 0.2, 0.3]}]}),
                );
            } else {
                panic!("unexpected test request: {line}");
            }
        }
        lines
    }

    pub(crate) fn lost_delete_service(points: Value) -> (String, std::thread::JoinHandle<bool>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let service = std::thread::spawn(move || {
            use crate::vector::code_symbols::tests::{accept_with_timeout, read_http_request};

            while let Ok(mut stream) =
                accept_with_timeout(&listener, std::time::Duration::from_secs(5))
            {
                let request = read_http_request(&mut stream);
                let line = request.lines().next().unwrap();
                if line.contains("/points/delete") {
                    return true;
                }
                let response = if line.starts_with("GET ") {
                    json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}})
                } else {
                    json!({"result": {"count": 1, "points": points, "next_page_offset": null}})
                };
                respond(&mut stream, response);
            }
            false
        });
        (url, service)
    }

    pub(crate) fn seed_projected_vectors(
        conn: &mut postgres::Client,
        machine: uuid::Uuid,
        project: uuid::Uuid,
    ) {
        let source = uuid::Uuid::new_v4();
        conn.execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1)",
            &[&source],
        )
        .expect("pinned source project");
        for (owner, path) in [(project, "src/a.rs"), (source, "src/pinned.rs")] {
            conn.execute(
                "INSERT INTO code_indexed_files
                    (id, project_id, file_path, language, content_hash, indexed_at,
                     graph_sync_attempted_at, vectors_synced)
                 VALUES (gen_random_uuid(), $1, $2, 'rust', 'h', now(), now(), TRUE)",
                &[&owner, &path],
            )
            .expect("synced file");
        }
        conn.execute(
            "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
             VALUES ($1, $2, 'src/a.rs', 'h')",
            &[&machine, &project],
        )
        .expect("file state");
        conn.execute(
            "INSERT INTO code_overlay_pins
                (machine_id, overlay_project_id, file_path, source_project_id, content_hash,
                 vector_projected, vector_attempted_at)
             VALUES ($1, $2, 'src/pinned.rs', $3, 'h', TRUE, now())",
            &[&machine, &project, &source],
        )
        .expect("projected pin");
    }

    pub(crate) fn projected_vectors(
        conn: &mut postgres::Client,
        project: uuid::Uuid,
    ) -> (bool, bool, bool) {
        let row = conn
            .query_one(
                "SELECT f.vectors_synced, p.vector_projected, p.vector_attempted_at IS NULL
                 FROM code_indexed_files f
                 JOIN code_overlay_pins p ON p.overlay_project_id = f.project_id
                 WHERE f.project_id = $1",
                &[&project],
            )
            .expect("the file and its pin must remain");
        (row.get(0), row.get(1), row.get(2))
    }

    pub(crate) fn respond(stream: &mut TcpStream, body: Value) {
        let body = body.to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write response");
    }

    /// Writes version `hash` of `FILE` and points this machine's state at it.
    pub(crate) fn seed_version(
        conn: &mut postgres::Client,
        project_id: &str,
        hash: &str,
        with_symbol: bool,
    ) {
        let machine_id = gobby_core::machine::read_local_machine_id().expect("machine");
        let file = IndexedFile {
            id: IndexedFile::make_id(project_id, FILE, hash),
            project_id: project_id.to_string(),
            file_path: FILE.to_string(),
            language: "rust".to_string(),
            content_hash: hash.to_string(),
            symbol_count: usize::from(with_symbol),
            byte_size: 16,
            indexed_at: String::new(),
        };
        api::upsert_file(conn, &file).expect("upsert content version");
        if with_symbol {
            let symbol = Symbol {
                id: Symbol::make_id(project_id, FILE, hash, "run", "function", 0),
                project_id: project_id.to_string(),
                file_path: FILE.to_string(),
                name: "run".to_string(),
                qualified_name: "run".to_string(),
                kind: "function".to_string(),
                language: "rust".to_string(),
                byte_start: 0,
                byte_end: 3,
                line_start: 1,
                line_end: 1,
                signature: Some("fn run()".to_string()),
                docstring: None,
                parent_symbol_id: None,
                file_content_hash: hash.to_string(),
                content_hash: format!("{hash}-run"),
                summary: None,
                created_at: String::new(),
                updated_at: String::new(),
            };
            api::upsert_symbols(conn, &[symbol]).expect("upsert symbol");
        }
        api::file_state::upsert_file_state(
            conn,
            &machine_id,
            &file,
            std::path::Path::new("/tmp/projection-sync"),
            api::IndexWriteMode::Overlay,
        )
        .expect("point file state");
    }

    /// Returns `(vectors_synced, attempt_is_null)` for version `hash` of `FILE`.
    pub(super) fn vector_flags(
        conn: &mut postgres::Client,
        project_id: &str,
        hash: &str,
    ) -> (bool, bool) {
        let project_uuid = db::id_param(project_id).expect("uuid");
        let row = conn
            .query_one(
                "SELECT vectors_synced, vector_sync_attempted_at IS NULL
                 FROM code_indexed_files
                 WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
                &[&project_uuid, &FILE, &hash],
            )
            .expect("load vector flags");
        (row.get(0), row.get(1))
    }

    pub(super) fn unique_project_id() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_nanos();
        uuid::Uuid::new_v5(
            &crate::models::CODE_INDEX_UUID_NAMESPACE,
            format!("gcode-projection-sync-{}-{nanos}", std::process::id()).as_bytes(),
        )
        .to_string()
    }

    pub(crate) struct ProjectCleanup {
        database_url: String,
        project_id: String,
    }

    impl ProjectCleanup {
        /// Clears leftovers, seeds this machine's project state, and removes
        /// the project's rows on drop.
        pub(super) fn new(
            conn: &mut postgres::Client,
            database_url: &str,
            project_id: &str,
        ) -> Self {
            cleanup(conn, project_id).expect("pre-clean test project rows");
            let machine_id = gobby_core::machine::read_local_machine_id().expect("machine");
            api::upsert_project_stats(
                conn,
                &machine_id,
                &IndexedProject {
                    id: project_id.to_string(),
                    root_path: format!("/tmp/{project_id}"),
                    total_files: 1,
                    total_symbols: 1,
                    last_indexed_at: String::new(),
                    index_duration_ms: 0,
                    total_eligible_files: None,
                    indexer_version: None,
                },
                api::IndexWriteMode::Overlay,
                true,
            )
            .expect("seed project");
            Self {
                database_url: database_url.to_string(),
                project_id: project_id.to_string(),
            }
        }
    }

    fn collection_only_vector_service(ctx: &mut Context) -> thread::JoinHandle<Vec<String>> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind collection service");
        listener
            .set_nonblocking(true)
            .expect("nonblocking collection service");
        let url = format!("http://{}", listener.local_addr().expect("service address"));
        ctx.qdrant = Some(QdrantConfig {
            url: Some(url.clone()),
            api_key: None,
        });
        ctx.embedding = Some(EmbeddingConfig {
            api_base: format!("{url}/v1"),
            model: "embed-small".to_string(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        });
        ctx.code_vectors = CodeVectorSettings::with_vector_dim(Some(3));
        thread::spawn(move || {
            let mut stream = accept_with_timeout(&listener, Duration::from_secs(5))
                .expect("collection schema request");
            let request = read_http_request(&mut stream);
            respond(
                &mut stream,
                json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}),
            );
            vec![request]
        })
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires PostgreSQL test database URL"
    )]
    fn pinned_source_missing_retires_pin_without_retry() {
        let database_url =
            crate::test_env::postgres_test_database_url("pinned source missing retirement");
        let mut conn = db::connect_readwrite(&database_url).expect("connect");
        let (mut ctx, _source, _source_cleanup, _overlay_cleanup, root) =
            pinned_fixture(&mut conn, &database_url);
        std::fs::remove_file(root.path().join(FILE)).expect("delete pinned source from checkout");
        let server = collection_only_vector_service(&mut ctx);
        let lifecycle = direct_vector_lifecycle(&ctx);
        let mut state = VectorProjectionState {
            ctx: &ctx,
            conn,
            lifecycle,
        };
        let before = crate::visibility::visible_symbols_for_file(&mut state.conn, &ctx, FILE)
            .expect("pinned selector before retirement");
        assert!(
            !before.is_empty(),
            "the pin serves the deleted file's symbols before retirement"
        );

        let outcome = state
            .sync_file(FILE)
            .expect("a missing pinned source retires instead of failing");

        assert_eq!(
            outcome,
            ProjectionFileSyncOutcome::SkippedMissingIndexedFile
        );
        let after = crate::visibility::visible_symbols_for_file(&mut state.conn, &ctx, FILE)
            .expect("pinned selector after retirement");
        assert!(
            after.is_empty(),
            "retired pin's symbols left the pinned selector: {after:?}"
        );
        let requests = server.join().expect("collection service");
        assert!(
            requests.iter().all(|request| request.starts_with("GET ")),
            "a missing source must not reach the vector upsert: {requests:?}"
        );
        let mut check = db::connect_readwrite(&database_url).expect("check connection");
        let retained: i64 = check
            .query_one(
                "SELECT count(*) FROM code_overlay_pins
                 WHERE overlay_project_id = $1 AND file_path = $2",
                &[&db::id_param(&ctx.project_id).expect("overlay UUID"), &FILE],
            )
            .expect("pin count")
            .get(0);
        assert_eq!(
            retained, 0,
            "the deleted source's pin is retired, so no vector work is pending"
        );
        assert_eq!(
            state.sync_file(FILE).expect("later pass"),
            ProjectionFileSyncOutcome::SkippedMissingIndexedFile,
        );
    }

    impl Drop for ProjectCleanup {
        fn drop(&mut self) {
            if let Ok(mut conn) = db::connect_readwrite(&self.database_url) {
                let _ = cleanup(&mut conn, &self.project_id);
            }
        }
    }

    fn cleanup(conn: &mut postgres::Client, project_id: &str) -> anyhow::Result<()> {
        let project_uuid = db::id_param(project_id)?;
        for statement in [
            "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1 OR source_project_id = $1",
            "DELETE FROM code_indexed_file_states WHERE project_id = $1",
            "DELETE FROM code_indexed_project_states WHERE project_id = $1",
            "DELETE FROM code_symbols WHERE project_id = $1",
            "DELETE FROM code_indexed_files WHERE project_id = $1",
            "DELETE FROM code_indexed_projects WHERE id = $1",
        ] {
            conn.execute(statement, &[&project_uuid])?;
        }
        Ok(())
    }
}
