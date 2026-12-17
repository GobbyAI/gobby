use std::time::{SystemTime, UNIX_EPOCH};

use crate::db;
use crate::models::{
    CODE_INDEX_UUID_NAMESPACE, CallRelation, CallTargetKind, ContentChunk, HeritageKind,
    ImportRelation, IndexedFile, IndexedProject, InheritanceRelation, Symbol,
};

use super::api;

mod serial_db {
    use super::*;

    fn fact_insert_fixture(conn: &mut postgres::Client) -> postgres::Transaction<'_> {
        let mut tx = conn
            .transaction()
            .expect("start isolated fact-write transaction");
        tx.batch_execute(
            "CREATE TEMP TABLE code_imports (
                 LIKE public.code_imports INCLUDING IDENTITY,
                 UNIQUE (project_id, source_file, content_hash, target_module)
             ) ON COMMIT DROP;
             CREATE TEMP TABLE code_content_chunks (
                 LIKE public.code_content_chunks INCLUDING DEFAULTS,
                 PRIMARY KEY (id),
                 UNIQUE (project_id, file_path, content_hash, chunk_index)
             ) ON COMMIT DROP;
             CREATE TEMP TABLE fact_insert_statements (table_name text NOT NULL) ON COMMIT DROP;
             CREATE FUNCTION pg_temp.count_fact_insert() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 INSERT INTO fact_insert_statements VALUES (TG_TABLE_NAME);
                 RETURN NULL;
             END;
             $$;
             CREATE TRIGGER count_import_insert AFTER INSERT ON code_imports
                 FOR EACH STATEMENT EXECUTE FUNCTION pg_temp.count_fact_insert();
             CREATE TRIGGER count_chunk_insert AFTER INSERT ON code_content_chunks
                 FOR EACH STATEMENT EXECUTE FUNCTION pg_temp.count_fact_insert();",
        )
        .expect("create transaction-local fact tables with statement counters");
        tx
    }

    fn content_chunk(project_id: &str, chunk_index: usize) -> ContentChunk {
        let file_path = "src/lib.rs";
        let content_hash = "file-hash";
        ContentChunk {
            id: ContentChunk::make_id(project_id, file_path, content_hash, chunk_index),
            project_id: project_id.to_string(),
            file_path: file_path.to_string(),
            content_hash: content_hash.to_string(),
            chunk_index,
            line_start: chunk_index + 1,
            line_end: chunk_index + 1,
            content: format!("chunk {chunk_index}"),
            language: "rust".to_string(),
            created_at: String::new(),
        }
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn api_import_inserts_are_bounded_batches() {
        let (mut conn, _) = connect_test_db();
        let mut tx = fact_insert_fixture(&mut conn);
        let project_id = unique_test_project_id("gcode-api-import-batches");
        let file_path = "src/lib.rs";
        let mut imports: Vec<_> = (0..513)
            .map(|index| ImportRelation {
                file_path: file_path.to_string(),
                module_name: format!("module_{index}"),
            })
            .collect();
        imports.push(imports[0].clone());

        let old_import = ImportRelation {
            file_path: file_path.to_string(),
            module_name: "stale".to_string(),
        };
        for hash in ["old-hash", "file-hash"] {
            api::upsert_imports(
                &mut tx,
                &project_id,
                file_path,
                hash,
                std::slice::from_ref(&old_import),
            )
            .expect("seed old and current versions");
        }
        tx.batch_execute("TRUNCATE fact_insert_statements")
            .expect("reset insert counter after fixture writes");

        let inserted = api::upsert_imports(&mut tx, &project_id, file_path, "file-hash", &imports)
            .expect("replace imports with multiple batches and a duplicate");
        assert_eq!(inserted, 513, "count each distinct imported module once");
        let stored: (i64, i64) = {
            let row = tx.query_one(
                "SELECT COUNT(*) FILTER (WHERE content_hash = 'old-hash' AND target_module = 'stale'),
                        COUNT(*) FILTER (WHERE content_hash = 'file-hash' AND target_module = 'stale')
                 FROM code_imports", &[],
            ).expect("inspect version replacement");
            (row.get(0), row.get(1))
        };
        assert_eq!(stored, (1, 0), "replace only the current file version");
        let statements: i64 = tx
            .query_one("SELECT COUNT(*) FROM fact_insert_statements", &[])
            .expect("count import INSERT statements")
            .get(0);
        assert_eq!(
            statements, 3,
            "514 imports should use three bounded INSERT statements"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn api_content_chunk_inserts_are_bounded_batches() {
        let (mut conn, _) = connect_test_db();
        let mut tx = fact_insert_fixture(&mut conn);
        let project_id = unique_test_project_id("gcode-api-chunk-batches");
        let chunks: Vec<_> = (0..513)
            .map(|index| content_chunk(&project_id, index))
            .collect();

        let written = api::upsert_content_chunks(&mut tx, &chunks).expect("write chunk batches");
        assert_eq!(written, chunks.len());
        let (stored, statements): (i64, i64) = {
            let row = tx
                .query_one(
                    "SELECT (SELECT COUNT(*) FROM code_content_chunks), COUNT(*)
                 FROM fact_insert_statements",
                    &[],
                )
                .expect("count stored chunks and INSERT statements");
            (row.get(0), row.get(1))
        };
        assert_eq!(stored, 513);
        assert_eq!(
            statements, 3,
            "513 chunks should use three bounded INSERT statements"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn api_content_chunk_duplicate_ids_keep_input_order() {
        let (mut conn, _) = connect_test_db();
        let mut tx = fact_insert_fixture(&mut conn);
        let project_id = unique_test_project_id("gcode-api-chunk-conflicts");
        let first = content_chunk(&project_id, 0);
        let mut second = first.clone();
        second.content = "second occurrence".to_string();
        second.line_start = 10;
        second.line_end = 20;
        second.language = "python".to_string();

        let mut chunks = vec![first, second];
        chunks.extend((1..256).map(|index| content_chunk(&project_id, index)));
        let mut last = chunks[1].clone();
        last.content = "final occurrence".to_string();
        last.line_start = 30;
        last.line_end = 40;
        chunks.push(last);

        let written = api::upsert_content_chunks(&mut tx, &chunks).expect("upsert repeated IDs");
        assert_eq!(written, chunks.len(), "replacements count as writes");
        let row = tx.query_one(
            "SELECT content, line_start, line_end, language FROM code_content_chunks WHERE id = $1",
            &[&db::id_param(&chunks[0].id).expect("test chunk id is a uuid")],
        ).expect("read stored duplicate chunk");
        let stored: (String, i32, i32, String) = (row.get(0), row.get(1), row.get(2), row.get(3));
        assert_eq!(
            stored,
            ("final occurrence".to_string(), 30, 40, "rust".to_string())
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn api_upsert_symbols_preserves_same_hash_summary_and_clears_changed_hash() {
        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-api-symbol-upsert");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_project(&mut conn, &project_id);

        let rel = "src/lib.rs";
        api::upsert_file(
            &mut conn,
            &indexed_file(&project_id, rel, "file-hash", 1, 16),
        )
        .expect("seed indexed file");
        let mut symbol = test_symbol(
            &project_id,
            rel,
            "file-hash",
            "tracked",
            0,
            "content-hash-v1",
        );
        symbol.summary = Some("daemon summary".to_string());
        assert_eq!(
            api::upsert_symbols(&mut conn, &[symbol.clone()]).expect("insert symbol"),
            1
        );
        assert_eq!(
            symbol_summary(&mut conn, &symbol.id),
            Some("daemon summary".to_string())
        );

        let mut same_hash_update = symbol.clone();
        same_hash_update.signature = Some("fn tracked(value: i32)".to_string());
        same_hash_update.summary = Some("incoming replacement summary".to_string());
        assert_eq!(
            api::upsert_symbols(&mut conn, &[same_hash_update]).expect("same-hash upsert"),
            1
        );
        assert_eq!(
            symbol_summary(&mut conn, &symbol.id),
            Some("daemon summary".to_string()),
            "same-hash upserts must preserve existing summaries"
        );

        let mut changed_hash_update = symbol.clone();
        changed_hash_update.content_hash = "content-hash-v2".to_string();
        changed_hash_update.summary = Some("incoming stale summary".to_string());
        assert_eq!(
            api::upsert_symbols(&mut conn, &[changed_hash_update]).expect("changed-hash upsert"),
            1
        );
        assert_eq!(
            symbol_summary(&mut conn, &symbol.id),
            None,
            "content-hash changes must clear existing summaries"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn api_upsert_file_preserves_immutable_content_and_projection_state_on_conflict() {
        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-api-file-upsert");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_project(&mut conn, &project_id);

        let rel = "src/lib.rs";
        let mut file = indexed_file(&project_id, rel, "file-hash-v1", 1, 16);
        api::upsert_file(&mut conn, &file).expect("insert indexed file");
        let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
        api::file_state::upsert_file_state(
            &mut conn,
            &machine_id,
            &file,
            std::path::Path::new("/tmp/test-view"),
            api::IndexWriteMode::Overlay,
        )
        .expect("insert indexed file state");

        let attempt = db::mark_vector_sync_attempted(&mut conn, &project_id, rel)
            .expect("mark vector attempt")
            .expect("live row");
        assert_eq!(
            vector_sync_state(&mut conn, &project_id, rel),
            (false, true)
        );
        assert!(
            db::mark_vectors_synced(
                &mut conn,
                &project_id,
                rel,
                &attempt.content_hash,
                attempt.attempted_at,
            )
            .expect("mark vectors synced")
        );
        assert_eq!(
            db::reset_vectors_sync_for_project(&mut conn, &project_id).expect("reset vectors"),
            1
        );
        assert_eq!(
            vector_sync_state(&mut conn, &project_id, rel),
            (false, false)
        );
        let attempts = db::mark_unsynced_vector_sync_attempted(&mut conn, &project_id)
            .expect("mark project vector attempt");
        assert_eq!(attempts.keys().collect::<Vec<_>>(), vec![rel]);
        let attempt = &attempts[rel];
        assert!(
            db::mark_vectors_synced(
                &mut conn,
                &project_id,
                rel,
                &attempt.content_hash,
                attempt.attempted_at,
            )
            .expect("mark file vectors synced")
        );
        assert_eq!(vector_sync_state(&mut conn, &project_id, rel), (true, true));

        let file_uuid = db::id_param(&file.id).expect("indexed-file id is a uuid");
        conn.execute(
            "UPDATE code_indexed_files
         SET graph_synced = true,
             graph_sync_attempted_at = NOW()
         WHERE id = $1",
            &[&file_uuid],
        )
        .expect("mark projections synced");

        file.content_hash = "file-hash-v2".to_string();
        file.symbol_count = 2;
        file.byte_size = 32;
        api::upsert_file(&mut conn, &file).expect("conflict upsert indexed file");

        let row = conn
            .query_one(
                "SELECT content_hash,
                    symbol_count,
                    byte_size,
                    graph_synced,
                    vectors_synced,
                    graph_sync_attempted_at IS NULL,
                    vector_sync_attempted_at IS NULL
             FROM code_indexed_files
             WHERE id = $1",
                &[&file_uuid],
            )
            .expect("load indexed file row");
        let content_hash: String = row.get(0);
        let symbol_count: i32 = row.get(1);
        let byte_size: i32 = row.get(2);
        let graph_synced: bool = row.get(3);
        let vectors_synced: bool = row.get(4);
        let graph_attempt_cleared: bool = row.get(5);
        let vector_attempt_cleared: bool = row.get(6);

        assert_eq!(content_hash, "file-hash-v1");
        assert_eq!(symbol_count, 2);
        assert_eq!(byte_size, 32);
        assert!(graph_synced, "existing content keeps its graph projection");
        assert!(
            vectors_synced,
            "existing content keeps its vector projection"
        );
        assert!(
            !graph_attempt_cleared,
            "existing content keeps the graph sync attempt timestamp"
        );
        assert!(
            !vector_attempt_cleared,
            "existing content keeps the vector sync attempt timestamp"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn cross_machine_states_widen_orphan_keep_set_and_projection_resets() {
        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-cross-machine-keep");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_project(&mut conn, &project_id);

        let local_machine = gobby_core::machine::read_local_machine_id().expect("read machine id");
        let foreign_machine = uuid::Uuid::new_v5(
            &CODE_INDEX_UUID_NAMESPACE,
            format!("{project_id}:foreign-machine").as_bytes(),
        )
        .to_string();
        crate::test_env::seed_test_machine(&mut conn, &foreign_machine)
            .expect("seed foreign machine");
        seed_project_for_machine(&mut conn, &foreign_machine, &project_id);

        let local_file = indexed_file(&project_id, "src/local.rs", "hash-local", 1, 16);
        api::upsert_file(&mut conn, &local_file).expect("insert local file");
        api::file_state::upsert_file_state(
            &mut conn,
            &local_machine,
            &local_file,
            std::path::Path::new("/tmp/local-view"),
            api::IndexWriteMode::Overlay,
        )
        .expect("local file state");

        let foreign_file = indexed_file(&project_id, "src/foreign.rs", "hash-foreign", 1, 16);
        api::upsert_file(&mut conn, &foreign_file).expect("insert foreign file");
        api::file_state::upsert_file_state(
            &mut conn,
            &foreign_machine,
            &foreign_file,
            std::path::Path::new("/tmp/foreign-view"),
            api::IndexWriteMode::Overlay,
        )
        .expect("foreign file state");

        // Content referenced by no machine stays out of the keep-set.
        let orphan_file = indexed_file(&project_id, "src/orphan.rs", "hash-orphan", 1, 16);
        api::upsert_file(&mut conn, &orphan_file).expect("insert orphan file");

        assert_eq!(
            db::list_indexed_file_paths(
                &mut conn,
                &project_id,
                &gobby_core::machine::read_local_machine_id().expect("machine id"),
            )
            .expect("local paths"),
            vec!["src/local.rs".to_string()]
        );
        assert_eq!(
            db::list_all_machine_indexed_file_paths(&mut conn, &project_id).expect("all paths"),
            vec!["src/foreign.rs".to_string(), "src/local.rs".to_string()],
            "orphan cleanup keep-set must span every machine's file states"
        );

        // Clear/rebuild wipe the shared projections, so the resets must cover
        // rows referenced only by other machines and skip unreferenced rows.
        conn.execute(
            "UPDATE code_indexed_files
             SET vectors_synced = true, graph_synced = true
             WHERE project_id = $1",
            &[&db::id_param(&project_id).expect("test project id is a uuid")],
        )
        .expect("mark project rows synced");

        assert_eq!(
            db::reset_vectors_sync_for_project(&mut conn, &project_id).expect("reset vectors"),
            2,
            "vector reset must cover both machines' referenced rows only"
        );
        assert_eq!(
            db::reset_graph_sync_for_project(&mut conn, &project_id).expect("reset graph"),
            2,
            "graph reset must cover both machines' referenced rows only"
        );
        let (foreign_vectors_synced, _) =
            vector_sync_state(&mut conn, &project_id, "src/foreign.rs");
        assert!(
            !foreign_vectors_synced,
            "foreign machine's referenced row must drop to unsynced"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn incomplete_projection_content_version_is_not_adopted() {
        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-api-incomplete-adoption");
        let machine_id = unique_test_project_id("gcode-api-incomplete-adoption-machine");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        crate::test_env::seed_test_machine(&mut conn, &machine_id).expect("seed test machine");
        seed_project_for_machine(&mut conn, &machine_id, &project_id);

        let file = indexed_file(&project_id, "src/lib.rs", "file-hash", 1, 16);
        api::upsert_file(&mut conn, &file).expect("seed incomplete content version");
        assert!(
            !api::file_state::adopt_file_state(
                &mut conn,
                &machine_id,
                &project_id,
                &file.file_path,
                &file.content_hash,
                std::path::Path::new("/tmp/test-view"),
                api::IndexWriteMode::Overlay,
            )
            .expect("reject incomplete adoption")
        );

        conn.execute(
            "UPDATE code_indexed_files
             SET graph_synced = TRUE, vectors_synced = TRUE
             WHERE id = $1",
            &[&uuid::Uuid::parse_str(&file.id).expect("valid file id")],
        )
        .expect("complete projection state");
        assert!(
            api::file_state::adopt_file_state(
                &mut conn,
                &machine_id,
                &project_id,
                &file.file_path,
                &file.content_hash,
                std::path::Path::new("/tmp/test-view"),
                api::IndexWriteMode::Overlay,
            )
            .expect("adopt complete content version")
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn api_upsert_imports_and_calls_report_rows_inserted_not_input_len() {
        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-api-relation-upsert");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_project(&mut conn, &project_id);

        let rel = "src/lib.rs";
        api::upsert_file(
            &mut conn,
            &indexed_file(&project_id, rel, "file-hash", 0, 16),
        )
        .expect("seed indexed file");
        let import = ImportRelation {
            file_path: rel.to_string(),
            module_name: "std::fs".to_string(),
        };
        assert_eq!(
            api::upsert_imports(
                &mut conn,
                &project_id,
                rel,
                "file-hash",
                &[import.clone(), import],
            )
            .expect("upsert duplicate imports"),
            1
        );

        let call = CallRelation::new(
            Symbol::make_id(&project_id, rel, "file-hash", "caller", "function", 0),
            "read_to_string".to_string(),
            rel.to_string(),
            7,
        );
        assert_eq!(
            api::upsert_calls(
                &mut conn,
                &project_id,
                rel,
                "file-hash",
                &[call.clone(), call],
            )
            .expect("upsert duplicate calls"),
            1
        );

        let project_uuid = db::id_param(&project_id).expect("test project id is a uuid");
        let import_count: i64 = conn
            .query_one(
                "SELECT COUNT(*) FROM code_imports WHERE project_id = $1",
                &[&project_uuid],
            )
            .expect("count imports")
            .get(0);
        let call_count: i64 = conn
            .query_one(
                "SELECT COUNT(*) FROM code_calls WHERE project_id = $1",
                &[&project_uuid],
            )
            .expect("count calls")
            .get(0);
        assert_eq!(import_count, 1);
        assert_eq!(call_count, 1);
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn api_upsert_inheritance_reports_rows_inserted_not_input_len() {
        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-api-inheritance-upsert");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_project(&mut conn, &project_id);

        let rel = "src/lib.rs";
        api::upsert_file(
            &mut conn,
            &indexed_file(&project_id, rel, "file-hash", 0, 16),
        )
        .expect("seed indexed file");
        let source_id = Symbol::make_id(&project_id, rel, "file-hash", "Derived", "class", 0);
        let relation = InheritanceRelation {
            source_symbol_id: Some(source_id),
            source_name: "Derived".to_string(),
            source_kind: CallTargetKind::Symbol,
            source_external_module: None,
            target_symbol_id: None,
            target_name: "Base".to_string(),
            target_kind: CallTargetKind::Unresolved,
            target_external_module: None,
            heritage_kind: HeritageKind::Inherits,
            file_path: rel.to_string(),
            content_hash: "file-hash".to_string(),
            line: 3,
        };
        assert_eq!(
            api::upsert_inheritance(
                &mut conn,
                &project_id,
                rel,
                "file-hash",
                &[relation.clone(), relation],
            )
            .expect("upsert duplicate inheritance"),
            1
        );

        let project_uuid = db::id_param(&project_id).expect("test project id is a uuid");
        let inheritance_count: i64 = conn
            .query_one(
                "SELECT COUNT(*) FROM code_inheritance WHERE project_id = $1",
                &[&project_uuid],
            )
            .expect("count inheritance")
            .get(0);
        assert_eq!(inheritance_count, 1);
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn unsynced_vector_attempt_skips_synced_files_and_returns_cas_tokens() {
        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-vector-resume");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_project(&mut conn, &project_id);
        let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
        for rel in ["src/done.rs", "src/unsynced.rs"] {
            let file = indexed_file(&project_id, rel, &format!("{rel}-hash"), 1, 16);
            api::upsert_file(&mut conn, &file).expect("insert indexed file");
            api::file_state::upsert_file_state(
                &mut conn,
                &machine_id,
                &file,
                std::path::Path::new("/tmp/test-view"),
                api::IndexWriteMode::Overlay,
            )
            .expect("insert indexed file state");
        }
        let done = db::mark_vector_sync_attempted(&mut conn, &project_id, "src/done.rs")
            .expect("mark done attempt")
            .expect("live row");
        assert!(
            db::mark_vectors_synced(
                &mut conn,
                &project_id,
                "src/done.rs",
                &done.content_hash,
                done.attempted_at,
            )
            .expect("mark done synced")
        );

        let attempts = db::mark_unsynced_vector_sync_attempted(&mut conn, &project_id)
            .expect("mark unsynced attempts");

        assert_eq!(
            attempts.keys().cloned().collect::<Vec<_>>(),
            vec!["src/unsynced.rs".to_string()]
        );
        assert_eq!(
            vector_sync_state(&mut conn, &project_id, "src/done.rs"),
            (true, true)
        );
        let unsynced = &attempts["src/unsynced.rs"];
        assert!(
            db::mark_vectors_synced(
                &mut conn,
                &project_id,
                "src/unsynced.rs",
                &unsynced.content_hash,
                unsynced.attempted_at,
            )
            .expect("mark the unsynced file synced")
        );
        assert_eq!(
            vector_sync_state(&mut conn, &project_id, "src/unsynced.rs"),
            (true, true)
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    #[cfg_attr(
        not(gcode_postgres_tests),
        ignore = "requires a PostgreSQL test database URL"
    )]
    fn rebuild_resume_retries_a_file_with_a_skipped_symbol() {
        use crate::commands::vector::RebuildSync;
        use crate::vector::code_symbols::RebuiltSymbol::{Skipped, Upserted};

        let (mut conn, database_url) = connect_test_db();
        let project_id = unique_test_project_id("gcode-vector-skip-resume");
        cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
        let _cleanup = ProjectCleanup {
            database_url,
            project_id: project_id.clone(),
        };
        seed_project(&mut conn, &project_id);
        let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
        for rel in ["src/a.rs", "src/b.rs", "src/c.rs", "src/empty.rs"] {
            let file = indexed_file(&project_id, rel, &format!("{rel}-hash"), 1, 16);
            api::upsert_file(&mut conn, &file).expect("insert indexed file");
            api::file_state::upsert_file_state(
                &mut conn,
                &machine_id,
                &file,
                std::path::Path::new("/tmp/test-view"),
                api::IndexWriteMode::Overlay,
            )
            .expect("insert indexed file state");
        }
        let synced =
            |conn: &mut postgres::Client, rel: &str| vector_sync_state(conn, &project_id, rel).0;

        // First run: a.rs has one symbol skipped (its source was edited), b.rs
        // completes, and the run is interrupted before c.rs and before the
        // no-symbol pass.
        let attempts = db::mark_unsynced_vector_sync_attempted(&mut conn, &project_id)
            .expect("first attempts");
        let mut first = RebuildSync::new(
            attempts,
            ["src/a.rs", "src/a.rs", "src/b.rs", "src/c.rs"],
            0,
        );
        first.symbol_done(&mut conn, &project_id, "src/a.rs", Upserted);
        first.symbol_done(&mut conn, &project_id, "src/a.rs", Skipped);
        first.symbol_done(&mut conn, &project_id, "src/b.rs", Upserted);
        assert_eq!(first.files_synced, 1);
        assert!(!synced(&mut conn, "src/a.rs"));
        assert!(synced(&mut conn, "src/b.rs"));
        assert!(!synced(&mut conn, "src/c.rs"));

        // The edited source is restored to its indexed bytes, so no refresh
        // dirties a.rs; the resume must still pick it up.
        let attempts = db::mark_unsynced_vector_sync_attempted(&mut conn, &project_id)
            .expect("resume attempts");
        let mut resumed: Vec<_> = attempts.keys().cloned().collect();
        resumed.sort();
        assert_eq!(resumed, ["src/a.rs", "src/c.rs", "src/empty.rs"]);

        let mut second = RebuildSync::new(attempts, ["src/a.rs", "src/a.rs", "src/c.rs"], 1);
        second.symbol_done(&mut conn, &project_id, "src/a.rs", Upserted);
        second.symbol_done(&mut conn, &project_id, "src/a.rs", Upserted);
        second.symbol_done(&mut conn, &project_id, "src/c.rs", Upserted);
        second.finish(&mut conn, &project_id);
        assert_eq!(second.files_synced, 4);
        for rel in ["src/a.rs", "src/b.rs", "src/c.rs", "src/empty.rs"] {
            assert!(synced(&mut conn, rel), "{rel} synced after resume");
        }
    }
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn mark_graph_unsynced_clears_completion_and_attempt_for_selected_files() {
    let (mut conn, database_url) = connect_test_db();
    let project_id = unique_test_project_id("gcode-mark-graph-unsynced");
    cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
    let _cleanup = ProjectCleanup {
        database_url,
        project_id: project_id.clone(),
    };
    seed_project(&mut conn, &project_id);
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let file = indexed_file(&project_id, "src/lib.rs", "hash-1", 1, 16);
    api::upsert_file(&mut conn, &file).expect("insert indexed file");
    // The symbol the DEFINES writer keeps, which makes the version one repair expects in the graph.
    api::upsert_symbols(
        &mut conn,
        &[test_symbol(
            &project_id,
            "src/lib.rs",
            "hash-1",
            "tracked",
            0,
            "hash-1",
        )],
    )
    .expect("insert symbol");
    api::file_state::upsert_file_state(
        &mut conn,
        &machine_id,
        &file,
        std::path::Path::new("/tmp/test-view"),
        api::IndexWriteMode::Overlay,
    )
    .expect("set current indexed file");
    let old_file = indexed_file(&project_id, "src/lib.rs", "hash-old", 1, 16);
    api::upsert_file(&mut conn, &old_file).expect("insert historic indexed file");
    let empty_file = indexed_file(&project_id, "src/empty.rs", "hash-empty", 0, 0);
    api::upsert_file(&mut conn, &empty_file).expect("insert empty indexed file");
    api::file_state::upsert_file_state(
        &mut conn,
        &machine_id,
        &empty_file,
        std::path::Path::new("/tmp/test-view"),
        api::IndexWriteMode::Overlay,
    )
    .expect("set current empty indexed file");
    let file_id = db::id_param(&file.id).expect("file uuid");
    conn.execute(
        "UPDATE code_indexed_files
         SET graph_synced = TRUE, graph_sync_attempted_at = NOW()
         WHERE project_id = $1",
        &[&db::id_param(&project_id).expect("project uuid")],
    )
    .expect("mark graph synced");
    assert_eq!(
        api::graph_synced_files(&mut conn, &machine_id, &project_id)
            .expect("list graph candidates")
            .iter()
            .map(|file| file.file_path.as_str())
            .collect::<Vec<_>>(),
        vec!["src/lib.rs"]
    );

    assert_eq!(
        api::mark_graph_unsynced(
            &mut conn,
            &machine_id,
            &project_id,
            &["src/lib.rs".to_string()],
        )
        .expect("mark graph pending"),
        1
    );
    let row = conn
        .query_one(
            "SELECT graph_synced, graph_sync_attempted_at IS NULL
             FROM code_indexed_files WHERE id = $1",
            &[&file_id],
        )
        .expect("read graph state");
    assert!(!row.get::<_, bool>(0));
    assert!(row.get::<_, bool>(1));
    let historic_synced: bool = conn
        .query_one(
            "SELECT graph_synced FROM code_indexed_files WHERE id = $1",
            &[&db::id_param(&old_file.id).expect("historic file uuid")],
        )
        .expect("read historic graph state")
        .get(0);
    assert!(historic_synced);
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn project_stats_preserve_and_replace_indexer_version() {
    let (mut conn, database_url) = connect_test_db();
    let project_id = unique_test_project_id("gcode-indexer-version");
    cleanup_project(&mut conn, &project_id).expect("pre-clean test project rows");
    let _cleanup = ProjectCleanup {
        database_url,
        project_id: project_id.clone(),
    };
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let mut project = IndexedProject {
        id: project_id.clone(),
        root_path: format!("/tmp/{project_id}"),
        total_files: 1,
        total_symbols: 1,
        last_indexed_at: String::new(),
        index_duration_ms: 0,
        total_eligible_files: None,
        indexer_version: None,
    };
    api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &project,
        api::IndexWriteMode::Overlay,
        true,
    )
    .expect("seed null version");
    assert_eq!(
        api::project_indexer_version(&mut conn, &machine_id, &project_id)
            .expect("read null version"),
        None
    );

    project.indexer_version = Some("1.6.0".to_string());
    api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &project,
        api::IndexWriteMode::Overlay,
        true,
    )
    .expect("stamp version");
    project.indexer_version = None;
    api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &project,
        api::IndexWriteMode::Overlay,
        true,
    )
    .expect("preserve version");
    assert_eq!(
        api::project_indexer_version(&mut conn, &machine_id, &project_id)
            .expect("read version")
            .as_deref(),
        Some("1.6.0")
    );

    project.indexer_version = Some("1.6.1".to_string());
    api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &project,
        api::IndexWriteMode::Overlay,
        true,
    )
    .expect("replace version");
    assert_eq!(
        api::project_indexer_version(&mut conn, &machine_id, &project_id)
            .expect("read replacement")
            .as_deref(),
        Some("1.6.1")
    );
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn project_seed_modes_require_primary_checkout_and_allow_overlay() {
    let (mut conn, database_url) = connect_test_db();
    let project_id = unique_test_project_id("gcode-primary-mode");
    let overlay_id = unique_test_project_id("gcode-overlay-mode");
    cleanup_project(&mut conn, &project_id).expect("pre-clean primary rows");
    cleanup_project(&mut conn, &overlay_id).expect("pre-clean overlay rows");
    let _primary_cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: project_id.clone(),
    };
    let _overlay_cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: overlay_id.clone(),
    };
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let root = std::path::Path::new("/tmp/primary-checkout");
    let project_uuid = db::id_param(&project_id).expect("project uuid");
    let machine_uuid = db::id_param(&machine_id).expect("machine uuid");
    conn.execute(
        "INSERT INTO projects (id, name) VALUES ($1, $2)",
        &[&project_uuid, &format!("primary-{project_id}")],
    )
    .expect("seed registry project");
    conn.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1, $2, $3)",
        &[&machine_uuid, &project_uuid, &root.to_string_lossy()],
    )
    .expect("seed primary checkout");

    api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &project_id,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect("matching primary seed");
    let stale = api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &project_id,
        std::path::Path::new("/tmp/stale-checkout"),
        api::IndexWriteMode::Primary,
    )
    .expect_err("stale primary root");
    assert!(stale.to_string().contains("checkout"));
    let stale_cli = stale
        .downcast_ref::<crate::cli_error::CliError>()
        .expect("typed fence error");
    assert_eq!(stale_cli.code, "checkout_mismatch");
    assert!(
        stale_cli.message.contains("/tmp/stale-checkout"),
        "{}",
        stale_cli.message
    );
    assert!(
        stale_cli
            .message
            .contains("(registered: /tmp/primary-checkout)"),
        "{}",
        stale_cli.message
    );
    assert!(
        stale_cli.recovery.as_deref().is_some_and(|recovery| {
            recovery.contains(&format!(
                "gobby projects rebind {project_id} /tmp/stale-checkout"
            ))
        }),
        "{:?}",
        stale_cli.recovery
    );
    let matching_stats = IndexedProject {
        id: project_id.clone(),
        root_path: root.display().to_string(),
        total_files: 2,
        total_symbols: 3,
        last_indexed_at: String::new(),
        index_duration_ms: 4,
        total_eligible_files: None,
        indexer_version: None,
    };
    api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &matching_stats,
        api::IndexWriteMode::Primary,
        true,
    )
    .expect("matching primary stats");
    let mut stale_stats = matching_stats.clone();
    stale_stats.root_path = "/tmp/stale-checkout".to_string();
    api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &stale_stats,
        api::IndexWriteMode::Primary,
        true,
    )
    .expect_err("stale primary stats");

    let mut rebind_conn =
        gobby_core::postgres::connect_readwrite(&database_url).expect("connect rebind");
    rebind_conn
        .batch_execute("SET statement_timeout = '250ms'")
        .expect("set bounded rebind wait");
    {
        let mut seed_tx = conn.transaction().expect("begin primary seed writer");
        api::upsert_project_seed(
            &mut seed_tx,
            &machine_id,
            &project_id,
            root,
            api::IndexWriteMode::Primary,
        )
        .expect("seed writer holds checkout lock");
        let blocked = rebind_conn
            .execute(
                "UPDATE project_checkouts SET root_path = $3
                 WHERE machine_id = $1 AND project_id = $2",
                &[
                    &machine_uuid,
                    &project_uuid,
                    &"/tmp/primary-checkout-rebound",
                ],
            )
            .expect_err("rebind must wait for seed writer");
        assert_eq!(blocked.code().map(|code| code.code()), Some("57014"));
        seed_tx.commit().expect("commit primary seed writer");
    }
    {
        let mut stats_tx = conn.transaction().expect("begin primary stats writer");
        api::upsert_project_stats(
            &mut stats_tx,
            &machine_id,
            &matching_stats,
            api::IndexWriteMode::Primary,
            true,
        )
        .expect("stats writer holds checkout lock");
        let blocked = rebind_conn
            .execute(
                "UPDATE project_checkouts SET root_path = $3
                 WHERE machine_id = $1 AND project_id = $2",
                &[
                    &machine_uuid,
                    &project_uuid,
                    &"/tmp/primary-checkout-rebound",
                ],
            )
            .expect_err("rebind must wait for stats writer");
        assert_eq!(blocked.code().map(|code| code.code()), Some("57014"));
        stats_tx.commit().expect("commit primary stats writer");
    }
    rebind_conn
        .batch_execute("RESET statement_timeout")
        .expect("reset bounded rebind wait");
    rebind_conn
        .execute(
            "UPDATE project_checkouts SET root_path = $3
             WHERE machine_id = $1 AND project_id = $2",
            &[
                &machine_uuid,
                &project_uuid,
                &"/tmp/primary-checkout-rebound",
            ],
        )
        .expect("rebind after project writers commit");
    api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &project_id,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect_err("old-root seed cannot write after rebind");
    api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &matching_stats,
        api::IndexWriteMode::Primary,
        true,
    )
    .expect_err("old-root stats cannot write after rebind");
    api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &overlay_id,
        std::path::Path::new("/tmp/overlay-view"),
        api::IndexWriteMode::Overlay,
    )
    .expect("overlay seed without checkout");
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn primary_writes_without_registered_checkout_fail_before_writing_project_rows() {
    let (mut conn, database_url) = connect_test_db();
    let project_id = unique_test_project_id("gcode-unregistered-checkout");
    cleanup_project(&mut conn, &project_id).expect("pre-clean unregistered rows");
    let _cleanup = ProjectCleanup {
        database_url,
        project_id: project_id.clone(),
    };
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let root = std::path::Path::new("/tmp/unregistered-checkout");
    let project_uuid = db::id_param(&project_id).expect("project uuid");
    let expected_rebind = format!("gobby projects rebind {project_id} /tmp/unregistered-checkout");

    let seed_error = api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &project_id,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect_err("seed without a registered checkout");
    let seed_cli = seed_error
        .downcast_ref::<crate::cli_error::CliError>()
        .expect("typed fence error");
    assert_eq!(seed_cli.code, "checkout_required");
    assert!(
        seed_cli.message.contains(&project_id),
        "{}",
        seed_cli.message
    );
    assert!(
        seed_cli
            .message
            .contains("gcode computed root /tmp/unregistered-checkout"),
        "{}",
        seed_cli.message
    );
    let recovery = seed_cli.recovery.as_deref().expect("recovery hint");
    assert!(recovery.contains("`gobby init`"), "{recovery}");
    assert!(recovery.contains(&expected_rebind), "{recovery}");

    let stats_error = api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &IndexedProject {
            id: project_id.clone(),
            root_path: root.display().to_string(),
            total_files: 1,
            total_symbols: 1,
            last_indexed_at: String::new(),
            index_duration_ms: 1,
            total_eligible_files: None,
            indexer_version: None,
        },
        api::IndexWriteMode::Primary,
        true,
    )
    .expect_err("stats without a registered checkout");
    assert_eq!(
        stats_error
            .downcast_ref::<crate::cli_error::CliError>()
            .map(|error| error.code),
        Some("checkout_required"),
        "{stats_error:?}"
    );

    // The fence runs before the shared code_indexed_projects insert, so a
    // failed fence leaves nothing behind for the unregistered project.
    let project_rows: i64 = conn
        .query_one(
            "SELECT COUNT(*)::BIGINT FROM code_indexed_projects WHERE id = $1",
            &[&project_uuid],
        )
        .expect("count project rows")
        .get(0);
    assert_eq!(project_rows, 0);
    let state_rows: i64 = conn
        .query_one(
            "SELECT COUNT(*)::BIGINT FROM code_indexed_project_states WHERE project_id = $1",
            &[&project_uuid],
        )
        .expect("count project state rows")
        .get(0);
    assert_eq!(state_rows, 0);
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn file_state_modes_require_primary_checkout_and_allow_overlay() {
    let (mut conn, database_url) = connect_test_db();
    let project_id = unique_test_project_id("gcode-primary-file-mode");
    let overlay_id = unique_test_project_id("gcode-overlay-file-mode");
    cleanup_project(&mut conn, &project_id).expect("pre-clean primary rows");
    cleanup_project(&mut conn, &overlay_id).expect("pre-clean overlay rows");
    let _primary_cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: project_id.clone(),
    };
    let _overlay_cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: overlay_id.clone(),
    };
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let root = std::path::Path::new("/tmp/primary-file-checkout");
    let project_uuid = db::id_param(&project_id).expect("project uuid");
    let machine_uuid = db::id_param(&machine_id).expect("machine uuid");
    conn.execute(
        "INSERT INTO projects (id, name) VALUES ($1, $2)",
        &[&project_uuid, &format!("primary-file-{project_id}")],
    )
    .expect("seed registry project");
    conn.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1, $2, $3)",
        &[&machine_uuid, &project_uuid, &root.to_string_lossy()],
    )
    .expect("seed primary checkout");
    api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &project_id,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect("seed primary indexed project");
    let file = indexed_file(&project_id, "src/lib.rs", "hash-a", 1, 10);
    api::upsert_file(&mut conn, &file).expect("seed shared file");
    conn.execute(
        "UPDATE code_indexed_files SET graph_synced = true, vectors_synced = true
         WHERE id = $1",
        &[&db::id_param(&file.id).expect("file uuid")],
    )
    .expect("mark projections synced");

    api::file_state::upsert_file_state(
        &mut conn,
        &machine_id,
        &file,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect("matching primary file state");
    api::file_state::upsert_file_state(
        &mut conn,
        &machine_id,
        &file,
        std::path::Path::new("/tmp/stale-file-checkout"),
        api::IndexWriteMode::Primary,
    )
    .expect_err("stale primary file state");
    api::file_state::delete_file_state(
        &mut conn,
        &machine_id,
        &project_id,
        &file.file_path,
        std::path::Path::new("/tmp/stale-file-checkout"),
        api::IndexWriteMode::Primary,
    )
    .expect_err("stale primary delete");
    assert!(
        api::file_state::delete_file_state(
            &mut conn,
            &machine_id,
            &project_id,
            &file.file_path,
            root,
            api::IndexWriteMode::Primary,
        )
        .expect("matching primary delete")
    );
    assert!(
        api::file_state::adopt_file_state(
            &mut conn,
            &machine_id,
            &project_id,
            &file.file_path,
            &file.content_hash,
            root,
            api::IndexWriteMode::Primary,
        )
        .expect("matching primary adoption")
    );
    api::file_state::adopt_file_state(
        &mut conn,
        &machine_id,
        &project_id,
        &file.file_path,
        &file.content_hash,
        std::path::Path::new("/tmp/stale-file-checkout"),
        api::IndexWriteMode::Primary,
    )
    .expect_err("stale primary adoption");

    let mut rebind_conn =
        gobby_core::postgres::connect_readwrite(&database_url).expect("connect file rebind");
    rebind_conn
        .batch_execute("SET statement_timeout = '250ms'")
        .expect("set bounded file rebind wait");
    for writer in ["upsert", "adopt", "delete"] {
        let mut writer_tx = conn.transaction().expect("begin primary file writer");
        match writer {
            "upsert" => api::file_state::upsert_file_state(
                &mut writer_tx,
                &machine_id,
                &file,
                root,
                api::IndexWriteMode::Primary,
            ),
            "adopt" => api::file_state::adopt_file_state(
                &mut writer_tx,
                &machine_id,
                &project_id,
                &file.file_path,
                &file.content_hash,
                root,
                api::IndexWriteMode::Primary,
            )
            .map(|_| ()),
            "delete" => api::file_state::delete_file_state(
                &mut writer_tx,
                &machine_id,
                &project_id,
                &file.file_path,
                root,
                api::IndexWriteMode::Primary,
            )
            .map(|_| ()),
            _ => unreachable!("closed writer table"),
        }
        .expect("matching file writer holds checkout lock");
        let blocked = rebind_conn
            .execute(
                "UPDATE project_checkouts SET root_path = $3
                 WHERE machine_id = $1 AND project_id = $2",
                &[
                    &machine_uuid,
                    &project_uuid,
                    &"/tmp/primary-file-checkout-rebound",
                ],
            )
            .expect_err("rebind must wait for file writer");
        assert_eq!(
            blocked.code().map(|code| code.code()),
            Some("57014"),
            "{writer} must hold the checkout lock"
        );
        writer_tx.commit().expect("commit primary file writer");
    }
    rebind_conn
        .batch_execute("RESET statement_timeout")
        .expect("reset bounded file rebind wait");
    rebind_conn
        .execute(
            "UPDATE project_checkouts SET root_path = $3
             WHERE machine_id = $1 AND project_id = $2",
            &[
                &machine_uuid,
                &project_uuid,
                &"/tmp/primary-file-checkout-rebound",
            ],
        )
        .expect("rebind after file writers commit");
    api::file_state::upsert_file_state(
        &mut conn,
        &machine_id,
        &file,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect_err("old-root file upsert cannot write after rebind");
    api::file_state::adopt_file_state(
        &mut conn,
        &machine_id,
        &project_id,
        &file.file_path,
        &file.content_hash,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect_err("old-root adoption cannot write after rebind");
    api::file_state::delete_file_state(
        &mut conn,
        &machine_id,
        &project_id,
        &file.file_path,
        root,
        api::IndexWriteMode::Primary,
    )
    .expect_err("old-root delete cannot write after rebind");

    let overlay_file = indexed_file(&overlay_id, "src/overlay.rs", "hash-overlay", 1, 10);
    api::upsert_project_seed(
        &mut conn,
        &machine_id,
        &overlay_id,
        std::path::Path::new("/tmp/overlay-view"),
        api::IndexWriteMode::Overlay,
    )
    .expect("seed overlay indexed project");
    api::upsert_file(&mut conn, &overlay_file).expect("seed overlay shared file");
    api::file_state::upsert_file_state(
        &mut conn,
        &machine_id,
        &overlay_file,
        std::path::Path::new("/tmp/overlay-view"),
        api::IndexWriteMode::Overlay,
    )
    .expect("overlay file state without checkout");
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn primary_writer_blocks_rebind_and_stale_writer_cannot_repopulate() {
    let (mut writer_conn, database_url) = connect_test_db();
    let project_id = unique_test_project_id("gcode-primary-rebind-race");
    cleanup_project(&mut writer_conn, &project_id).expect("pre-clean race rows");
    let _cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: project_id.clone(),
    };
    let machine_id = gobby_core::machine::read_local_machine_id().expect("machine id");
    let machine_uuid = db::id_param(&machine_id).expect("machine uuid");
    let project_uuid = db::id_param(&project_id).expect("project uuid");
    let old_root = std::path::Path::new("/tmp/primary-race-old");
    let new_root = std::path::Path::new("/tmp/primary-race-new");
    writer_conn
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&project_uuid, &format!("primary-race-{project_id}")],
        )
        .expect("seed registry project");
    writer_conn
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
            &[&machine_uuid, &project_uuid, &old_root.to_string_lossy()],
        )
        .expect("seed primary checkout");
    api::upsert_project_seed(
        &mut writer_conn,
        &machine_id,
        &project_id,
        old_root,
        api::IndexWriteMode::Primary,
    )
    .expect("seed indexed project");
    let file = indexed_file(&project_id, "src/lib.rs", "race-hash", 1, 10);
    api::upsert_file(&mut writer_conn, &file).expect("seed shared file");

    let mut writer_tx = writer_conn.transaction().expect("begin primary writer");
    api::file_state::upsert_file_state(
        &mut writer_tx,
        &machine_id,
        &file,
        old_root,
        api::IndexWriteMode::Primary,
    )
    .expect("write primary selector while holding checkout lock");

    let mut rebind_conn =
        gobby_core::postgres::connect_readwrite(&database_url).expect("connect concurrent rebind");
    rebind_conn
        .batch_execute("SET statement_timeout = '250ms'")
        .expect("set bounded lock wait");
    let blocked = rebind_conn
        .execute(
            "UPDATE project_checkouts SET root_path = $3
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid, &new_root.to_string_lossy()],
        )
        .expect_err("rebind must wait for the primary writer transaction");
    assert_eq!(blocked.code().map(|code| code.code()), Some("57014"));

    writer_tx.commit().expect("commit primary writer");
    rebind_conn
        .batch_execute("RESET statement_timeout")
        .expect("reset bounded lock wait");
    let mut rebind_tx = rebind_conn.transaction().expect("begin rebind");
    rebind_tx
        .query_one(
            "SELECT 1 FROM project_checkouts
             WHERE machine_id = $1 AND project_id = $2 FOR UPDATE",
            &[&machine_uuid, &project_uuid],
        )
        .expect("lock checkout for rebind");
    rebind_tx
        .execute(
            "UPDATE project_checkouts SET root_path = $3
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid, &new_root.to_string_lossy()],
        )
        .expect("commit new checkout root");
    rebind_tx
        .execute(
            "DELETE FROM code_indexed_file_states
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid],
        )
        .expect("clear rebound machine selectors");
    rebind_tx.commit().expect("commit rebind");

    let selector_count: i64 = writer_conn
        .query_one(
            "SELECT COUNT(*)::BIGINT FROM code_indexed_file_states
             WHERE machine_id = $1 AND project_id = $2",
            &[&machine_uuid, &project_uuid],
        )
        .expect("count rebound selectors")
        .get(0);
    assert_eq!(selector_count, 0);
    api::file_state::upsert_file_state(
        &mut writer_conn,
        &machine_id,
        &file,
        old_root,
        api::IndexWriteMode::Primary,
    )
    .expect_err("stale writer cannot repopulate after rebind");
}

fn connect_test_db() -> (postgres::Client, String) {
    let database_url = crate::test_env::postgres_test_database_url("postgres API SQL tests");
    let conn = gobby_core::postgres::connect_readwrite(&database_url)
        .expect("connect to PostgreSQL test database");
    (conn, database_url)
}

fn seed_project(conn: &mut postgres::Client, project_id: &str) {
    let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
    seed_project_for_machine(conn, &machine_id, project_id);
}

fn seed_project_for_machine(conn: &mut postgres::Client, machine_id: &str, project_id: &str) {
    api::upsert_project_stats(
        conn,
        machine_id,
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
    .expect("seed project row");
}

fn indexed_file(
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    symbol_count: usize,
    byte_size: usize,
) -> IndexedFile {
    IndexedFile {
        id: IndexedFile::make_id(project_id, file_path, content_hash),
        project_id: project_id.to_string(),
        file_path: file_path.to_string(),
        language: "rust".to_string(),
        content_hash: content_hash.to_string(),
        symbol_count,
        byte_size,
        indexed_at: String::new(),
    }
}

fn test_symbol(
    project_id: &str,
    file_path: &str,
    file_content_hash: &str,
    name: &str,
    byte_start: usize,
    content_hash: &str,
) -> Symbol {
    Symbol {
        id: Symbol::make_id(
            project_id,
            file_path,
            file_content_hash,
            name,
            "function",
            byte_start,
        ),
        project_id: project_id.to_string(),
        file_path: file_path.to_string(),
        name: name.to_string(),
        qualified_name: name.to_string(),
        kind: "function".to_string(),
        language: "rust".to_string(),
        byte_start,
        byte_end: byte_start + name.len(),
        line_start: 1,
        line_end: 1,
        signature: Some(format!("fn {name}()")),
        docstring: None,
        parent_symbol_id: None,
        file_content_hash: file_content_hash.to_string(),
        content_hash: content_hash.to_string(),
        summary: None,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

fn symbol_summary(conn: &mut postgres::Client, symbol_id: &str) -> Option<String> {
    conn.query_one(
        "SELECT summary FROM code_symbols WHERE id = $1",
        &[&db::id_param(symbol_id).expect("test symbol id is a uuid")],
    )
    .expect("load symbol summary")
    .get(0)
}

fn vector_sync_state(
    conn: &mut postgres::Client,
    project_id: &str,
    file_path: &str,
) -> (bool, bool) {
    let row = conn
        .query_one(
            "SELECT vectors_synced, vector_sync_attempted_at IS NOT NULL AS attempted
             FROM code_indexed_files
             WHERE project_id = $1 AND file_path = $2",
            &[
                &db::id_param(project_id).expect("test project id is a uuid"),
                &file_path,
            ],
        )
        .expect("load vector sync state");
    (row.get("vectors_synced"), row.get("attempted"))
}

fn unique_test_project_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after unix epoch")
        .as_nanos();
    uuid::Uuid::new_v5(
        &CODE_INDEX_UUID_NAMESPACE,
        format!("{prefix}-{nanos}").as_bytes(),
    )
    .to_string()
}

struct ProjectCleanup {
    database_url: String,
    project_id: String,
}

impl Drop for ProjectCleanup {
    fn drop(&mut self) {
        if let Ok(mut conn) = gobby_core::postgres::connect_readwrite(&self.database_url) {
            let _ = cleanup_project(&mut conn, &self.project_id);
        }
    }
}

fn cleanup_project(conn: &mut postgres::Client, project_id: &str) -> anyhow::Result<()> {
    let project_id = db::id_param(project_id)?;
    conn.execute(
        "DELETE FROM code_indexed_file_states WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_indexed_project_states WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_calls WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_inheritance WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_imports WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_content_chunks WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_symbols WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_indexed_files WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM code_indexed_projects WHERE id = $1",
        &[&project_id],
    )?;
    conn.execute(
        "DELETE FROM project_checkouts WHERE project_id = $1",
        &[&project_id],
    )?;
    conn.execute("DELETE FROM projects WHERE id = $1", &[&project_id])?;
    Ok(())
}
