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
        index_lease: None,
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

// --- the orphan sweep's hub rows (projects.py:99-260) ---

const ORPHAN: &str = "5a1e2b3c-4d5e-4f60-8a7b-8c9d0e1f2a3b";
const SOURCE: &str = "7b2c3d4e-5f60-4a7b-9c8d-9e0f1a2b3c4d";
const UNKNOWN: &str = "8c3d4e5f-6a7b-4c8d-8e9f-0a1b2c3d4e5f";

fn index(conn: &mut Client, id: &str) {
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1) ON CONFLICT DO NOTHING",
        &[&uuid(id)],
    )
    .expect("indexed project");
}

fn select_id(conn: &mut Client, machine: &str, id: &str) {
    index(conn, id);
    conn.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1, $2, '/fixture/root')",
        &[&uuid(machine), &uuid(id)],
    )
    .expect("selector");
}

/// The seeded system projects, whether or not the schema seeded them.
fn seed_system_projects(conn: &mut Client) {
    for id in CHECKOUT_FREE_PROJECT_IDS {
        conn.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            &[&uuid(id), &format!("system-{id}")],
        )
        .expect("system project");
    }
}

fn file(conn: &mut Client, id: &str, path: &str) {
    conn.execute(
        "INSERT INTO code_indexed_files (id, project_id, file_path, language, content_hash)
         VALUES (gen_random_uuid(), $1, $2, 'rust', 'h')",
        &[&uuid(id), &path],
    )
    .expect("file");
}

/// An overlay pin and a pin gap for `overlay` on `machine`, pinned to SOURCE's `src/a.rs`.
fn pin(conn: &mut Client, machine: &str, overlay: &str) {
    conn.execute(
        "INSERT INTO code_overlay_pins
            (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
         VALUES ($1, $2, 'src/a.rs', $3, 'h')",
        &[&uuid(machine), &uuid(overlay), &uuid(SOURCE)],
    )
    .expect("pin");
    conn.execute(
        "INSERT INTO code_overlay_pin_gaps (machine_id, overlay_project_id, file_path)
         VALUES ($1, $2, 'src/gap.rs')",
        &[&uuid(machine), &uuid(overlay)],
    )
    .expect("pin gap");
}

fn count(conn: &mut Client, sql: &str, id: &str) -> i64 {
    conn.query_one(sql, &[&uuid(id)]).expect("count").get(0)
}

fn indexed(conn: &mut Client, id: &str) -> bool {
    count(
        conn,
        "SELECT COUNT(*) FROM code_indexed_projects WHERE id = $1",
        id,
    ) == 1
}

fn files(conn: &mut Client, id: &str) -> i64 {
    count(
        conn,
        "SELECT COUNT(*) FROM code_indexed_files WHERE project_id = $1",
        id,
    )
}

/// `(pins, pin gaps)` held for `overlay` on every machine.
fn pins(conn: &mut Client, overlay: &str) -> (i64, i64) {
    (
        count(
            conn,
            "SELECT COUNT(*) FROM code_overlay_pins WHERE overlay_project_id = $1",
            overlay,
        ),
        count(
            conn,
            "SELECT COUNT(*) FROM code_overlay_pin_gaps WHERE overlay_project_id = $1",
            overlay,
        ),
    )
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn orphans_are_hub_wide_and_exclude_any_selected_or_registered_project() {
    let (_run, mut conn) = database();
    index(&mut conn, ORPHAN);
    // Selected only on another machine: alive.
    select_id(&mut conn, OTHER_MACHINE, SOURCE);
    // Registered, even soft-deleted, with no selector: the registry lifecycle owns it.
    index(&mut conn, PROJECT);
    register(&mut conn, true);

    assert_eq!(orphaned_projects(&mut conn).unwrap(), [ORPHAN]);
}

#[test]
fn orphans_come_oldest_update_first() {
    let (_run, mut conn) = database();
    index(&mut conn, UNKNOWN);
    index(&mut conn, ORPHAN);
    conn.execute(
        "UPDATE code_indexed_projects SET updated_at = now() - interval '1 hour' WHERE id = $1",
        &[&uuid(UNKNOWN)],
    )
    .unwrap();

    assert_eq!(orphaned_projects(&mut conn).unwrap(), [UNKNOWN, ORPHAN]);
}

#[test]
fn purging_an_orphan_deletes_its_row_content_and_pins_on_every_machine() {
    let (_run, mut conn) = database();
    select_id(&mut conn, MACHINE, SOURCE);
    file(&mut conn, SOURCE, "src/a.rs");
    index(&mut conn, ORPHAN);
    file(&mut conn, ORPHAN, "src/a.rs");
    file(&mut conn, ORPHAN, "src/b.rs");
    pin(&mut conn, MACHINE, ORPHAN);
    pin(&mut conn, OTHER_MACHINE, ORPHAN);

    let counts = purge_orphan(&mut conn, ORPHAN).unwrap();

    assert_eq!(
        counts,
        Some(PurgeCounts {
            files: 2,
            pins: 2,
            pin_gaps: 2,
            ..PurgeCounts::default()
        })
    );
    assert!(!indexed(&mut conn, ORPHAN));
    assert_eq!(files(&mut conn, ORPHAN), 0);
    assert_eq!(pins(&mut conn, ORPHAN), (0, 0));
    // The project the pins pointed at is untouched.
    assert!(indexed(&mut conn, SOURCE));
    assert_eq!(files(&mut conn, SOURCE), 1);
}

#[test]
fn a_revived_orphan_purge_deletes_nothing() {
    let (_run, mut conn) = database();
    select_id(&mut conn, MACHINE, SOURCE);
    file(&mut conn, SOURCE, "src/a.rs");
    // Revived by a selector on another machine.
    select_id(&mut conn, OTHER_MACHINE, ORPHAN);
    file(&mut conn, ORPHAN, "src/a.rs");
    pin(&mut conn, MACHINE, ORPHAN);
    // Revived by a registry row.
    index(&mut conn, PROJECT);
    register(&mut conn, false);

    for id in [ORPHAN, PROJECT] {
        assert_eq!(purge_orphan(&mut conn, id).unwrap(), None, "{id}");
        assert!(indexed(&mut conn, id), "{id}");
    }
    assert_eq!(files(&mut conn, ORPHAN), 1);
    // Pins go only when the row went.
    assert_eq!(pins(&mut conn, ORPHAN), (1, 1));
}

#[test]
fn purging_an_id_the_hub_does_not_index_deletes_nothing() {
    let (_run, mut conn) = database();
    select_id(&mut conn, MACHINE, SOURCE);
    file(&mut conn, SOURCE, "src/a.rs");
    pin(&mut conn, MACHINE, UNKNOWN);

    assert_eq!(purge_orphan(&mut conn, UNKNOWN).unwrap(), None);
    assert_eq!(pins(&mut conn, UNKNOWN), (1, 1));
}

#[test]
fn rootless_listing_targets_are_indexed_and_soft_deleted_projects_less_the_active_ones() {
    let (_run, mut conn) = database();
    index(&mut conn, UNKNOWN);
    select_id(&mut conn, MACHINE, SOURCE);
    index(&mut conn, ORPHAN);
    // Soft-deleted and not indexed: still a target.
    register(&mut conn, true);

    let targets = graph_listing_targets(&mut conn, &ids(&[SOURCE])).unwrap();

    let mut expected = ids(&[UNKNOWN, ORPHAN, PROJECT]);
    expected.sort_unstable();
    assert_eq!(targets, expected);
}

#[test]
fn a_live_registry_project_that_is_not_indexed_is_no_rootless_target() {
    let (_run, mut conn) = database();
    register(&mut conn, false);

    assert!(graph_listing_targets(&mut conn, &[]).unwrap().is_empty());
}

#[test]
fn adoption_gives_an_unknown_canonical_namespace_a_bare_orphan_row() {
    let (_run, mut conn) = database();
    seed_system_projects(&mut conn);
    register(&mut conn, false);

    let adopted = adopt_unknown_graph_projects(&mut conn, &ids(&[UNKNOWN, UNKNOWN])).unwrap();

    assert_eq!(adopted, [UNKNOWN]);
    assert!(indexed(&mut conn, UNKNOWN));
    // Never a selector or a registry row: the adopted row is an orphan.
    assert_eq!(
        count(
            &mut conn,
            "SELECT COUNT(*) FROM code_indexed_project_states WHERE project_id = $1",
            UNKNOWN,
        ),
        0
    );
    assert_eq!(
        count(
            &mut conn,
            "SELECT COUNT(*) FROM projects WHERE id = $1",
            UNKNOWN
        ),
        0
    );
    assert_eq!(orphaned_projects(&mut conn).unwrap(), [UNKNOWN]);
}

#[test]
fn adoption_skips_any_namespace_that_is_not_a_canonical_uuid() {
    let (_run, mut conn) = database();
    seed_system_projects(&mut conn);
    register(&mut conn, false);
    let names = vec![
        UNKNOWN.to_uppercase(),
        format!("{{{UNKNOWN}}}"),
        UNKNOWN.replace('-', ""),
        format!("{UNKNOWN}'); DELETE FROM projects; --"),
        "not-a-uuid".to_owned(),
        String::new(),
    ];

    let adopted = adopt_unknown_graph_projects(&mut conn, &names).unwrap();

    assert!(adopted.is_empty(), "{adopted:?}");
    assert!(!indexed(&mut conn, UNKNOWN));
    assert_eq!(
        count(
            &mut conn,
            "SELECT COUNT(*) FROM projects WHERE id = $1",
            PROJECT
        ),
        1
    );
}

#[test]
fn adoption_skips_a_namespace_any_hub_row_knows() {
    let (_run, mut conn) = database();
    seed_system_projects(&mut conn);
    // Registered but never indexed.
    register(&mut conn, false);
    // Indexed with no selector.
    index(&mut conn, ORPHAN);
    // A state row: a live index is writing it.
    select_id(&mut conn, OTHER_MACHINE, SOURCE);

    let adopted =
        adopt_unknown_graph_projects(&mut conn, &ids(&[PROJECT, ORPHAN, SOURCE])).unwrap();

    assert!(adopted.is_empty(), "{adopted:?}");
    assert!(!indexed(&mut conn, PROJECT));
}

#[test]
fn a_registry_of_only_the_seeded_system_projects_adopts_nothing() {
    let (_run, mut conn) = database();
    seed_system_projects(&mut conn);

    let adopted = adopt_unknown_graph_projects(&mut conn, &ids(&[UNKNOWN])).unwrap();

    assert!(adopted.is_empty(), "{adopted:?}");
    assert!(!indexed(&mut conn, UNKNOWN));
}
