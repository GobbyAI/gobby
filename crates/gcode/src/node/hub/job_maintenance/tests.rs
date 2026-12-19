use std::cell::Cell;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

use super::*;

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OTHER_MACHINE: &str = "0c9e2d41-8a7b-4f3c-b1d2-5e6f7a8b9c02";
const PROJECT: &str = "3d2c1b0a-9f8e-4d7c-8b6a-5f4e3d2c1b0a";

fn database() -> (RunDatabase, Client) {
    let base = database_url_for_tests().expect("isolated DATABASE_URL");
    let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)
        .expect("guarded test hub");
    let run = start_run_database(&guard).expect("run database");
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    gobby_core::schema::SchemaRunner::new(&mut conn, "public")
        .expect("schema runner")
        .with_catalog_lock_wait(
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()
        .expect("apply schema");
    let owner = Uuid::new_v4();
    conn.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'job-maintenance@example.invalid', 'fixture', 'fixture')",
        &[&owner],
    )
    .expect("machine owner");
    for machine in [MACHINE, OTHER_MACHINE] {
        conn.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&uuid(machine), &owner],
        )
        .expect("machine");
    }
    (run, conn)
}

fn uuid(value: &str) -> Uuid {
    Uuid::parse_str(value).expect("fixture uuid")
}

fn register(conn: &mut Client, deleted: bool) {
    conn.execute(
        "INSERT INTO projects (id, name, deleted_at)
         VALUES ($1, 'fixture', CASE WHEN $2 THEN now() END)",
        &[&uuid(PROJECT), &deleted],
    )
    .expect("registry row");
}

fn select(conn: &mut Client, machine: &str) {
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1) ON CONFLICT DO NOTHING",
        &[&uuid(PROJECT)],
    )
    .expect("indexed project");
    conn.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1, $2, '/fixture/root')",
        &[&uuid(machine), &uuid(PROJECT)],
    )
    .expect("selector");
}

fn selectors(conn: &mut Client) -> Vec<String> {
    conn.query(
        "SELECT machine_id::text FROM code_indexed_project_states
         WHERE project_id = $1 ORDER BY machine_id",
        &[&uuid(PROJECT)],
    )
    .expect("selectors")
    .iter()
    .map(|row| row.get(0))
    .collect()
}

/// `(store, attempts, last_error)` of every pending cleanup row for the project.
fn cleanup_rows(conn: &mut Client) -> Vec<(String, i32, String)> {
    conn.query(
        "SELECT store, attempts, last_error FROM code_index_projection_cleanup_pending
         WHERE project_id = $1 ORDER BY store",
        &[&uuid(PROJECT)],
    )
    .expect("cleanup rows")
    .iter()
    .map(|row| (row.get(0), row.get(1), row.get(2)))
    .collect()
}

fn sorted(mut machines: Vec<&str>) -> Vec<String> {
    machines.sort_unstable();
    machines.into_iter().map(str::to_owned).collect()
}

#[test]
fn registry_state_reads_absent_live_and_deleted_rows() {
    let (_run, mut conn) = database();
    assert_eq!(registry_state(&mut conn, PROJECT).unwrap(), (false, false));

    register(&mut conn, false);
    assert_eq!(registry_state(&mut conn, PROJECT).unwrap(), (true, false));

    conn.execute(
        "UPDATE projects SET deleted_at = now() WHERE id = $1",
        &[&uuid(PROJECT)],
    )
    .unwrap();
    assert_eq!(registry_state(&mut conn, PROJECT).unwrap(), (true, true));
}

#[test]
fn a_registered_stale_project_is_cleared_then_loses_only_this_machines_selector() {
    let (_run, mut conn) = database();
    register(&mut conn, false);
    select(&mut conn, MACHINE);
    select(&mut conn, OTHER_MACHINE);
    let cleared = Cell::new(0);

    let outcome = reconcile_stale_selector(&mut conn, MACHINE, PROJECT, "missing_root", || {
        cleared.set(cleared.get() + 1);
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome, ReconcileOutcome::Reconciled);
    // Python clears even while another machine still selects the project.
    assert_eq!(cleared.get(), 1);
    assert_eq!(selectors(&mut conn), sorted(vec![OTHER_MACHINE]));
    assert!(cleanup_rows(&mut conn).is_empty());
}

#[test]
fn a_failed_clear_keeps_the_selector_and_records_one_graph_row_per_attempt() {
    let (_run, mut conn) = database();
    register(&mut conn, false);
    select(&mut conn, MACHINE);

    for _ in 0..2 {
        let outcome =
            reconcile_stale_selector(&mut conn, MACHINE, PROJECT, "identity_mismatch", || {
                Err("falkor unreachable".to_owned())
            })
            .unwrap();
        assert_eq!(outcome, ReconcileOutcome::Failed);
    }

    assert_eq!(selectors(&mut conn), sorted(vec![MACHINE]));
    assert_eq!(
        cleanup_rows(&mut conn),
        vec![(
            "graph".to_owned(),
            2,
            "reconcile:identity_mismatch".to_owned()
        )]
    );
}

#[test]
fn a_deleted_registry_row_is_cleared_and_drops_only_this_machines_selector() {
    let (_run, mut conn) = database();
    register(&mut conn, true);
    select(&mut conn, MACHINE);
    select(&mut conn, OTHER_MACHINE);
    let cleared = Cell::new(false);

    let outcome = reconcile_stale_selector(&mut conn, MACHINE, PROJECT, "unregistered", || {
        cleared.set(true);
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome, ReconcileOutcome::Reconciled);
    assert!(cleared.get());
    assert_eq!(selectors(&mut conn), sorted(vec![OTHER_MACHINE]));
}

#[test]
fn a_project_with_no_registry_row_skips_the_clear_and_drops_its_selector() {
    let (_run, mut conn) = database();
    select(&mut conn, MACHINE);
    let cleared = Cell::new(false);

    let outcome = reconcile_stale_selector(&mut conn, MACHINE, PROJECT, "unregistered", || {
        cleared.set(true);
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome, ReconcileOutcome::Reconciled);
    assert!(!cleared.get());
    assert!(selectors(&mut conn).is_empty());
    assert!(cleanup_rows(&mut conn).is_empty());
}

#[test]
fn a_successful_clear_leaves_an_earlier_cleanup_row_in_place() {
    // Python's reconcile never clears a pending row; the cleanup retry pass owns that.
    let (_run, mut conn) = database();
    register(&mut conn, false);
    select(&mut conn, MACHINE);
    reconcile_stale_selector(&mut conn, MACHINE, PROJECT, "missing_root", || {
        Err("qdrant unreachable".to_owned())
    })
    .unwrap();

    reconcile_stale_selector(&mut conn, MACHINE, PROJECT, "missing_root", || Ok(())).unwrap();

    assert!(selectors(&mut conn).is_empty());
    assert_eq!(
        cleanup_rows(&mut conn),
        vec![("graph".to_owned(), 1, "reconcile:missing_root".to_owned())]
    );
}

fn context(database_url: &str, root: &std::path::Path) -> Context {
    Context {
        database_url: database_url.to_owned(),
        project_root: root.to_path_buf(),
        project_id: PROJECT.to_owned(),
        quiet: true,
        falkordb: None,
        qdrant: None,
        embedding: None,
        code_vectors: crate::config::CodeVectorSettings::default(),
        machine_id: MACHINE.to_owned(),
        runtime_config_capture_degraded: false,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: crate::config::ProjectIndexScope::Single,
    }
}

/// `(graph_synced, vectors_synced)` of the project's one file.
fn stamps(conn: &mut Client) -> (bool, bool) {
    let row = conn
        .query_one(
            "SELECT graph_synced, vectors_synced FROM code_indexed_files WHERE project_id = $1",
            &[&uuid(PROJECT)],
        )
        .expect("file stamps");
    (row.get(0), row.get(1))
}

/// Python's `gcode graph clear` exits non-zero without a graph store, and the reconcile
/// raises before `gcode vector clear` runs: nothing is cleared and no stamp moves.
#[test]
fn an_unconfigured_graph_store_fails_the_clear_before_any_stamp_moves() {
    let (run, mut conn) = database();
    register(&mut conn, false);
    select(&mut conn, MACHINE);
    conn.execute(
        "INSERT INTO code_indexed_files
            (id, project_id, file_path, language, content_hash, indexed_at,
             graph_synced, vectors_synced)
         VALUES (gen_random_uuid(), $1, 'src/a.rs', 'rust', 'h', now(), TRUE, TRUE)",
        &[&uuid(PROJECT)],
    )
    .expect("synced file");
    let root = tempfile::tempdir().expect("root");

    let outcome = clear_projections(&context(run.url(), root.path()));

    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(stamps(&mut conn), (true, true));
}
