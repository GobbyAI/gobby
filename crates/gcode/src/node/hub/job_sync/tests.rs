use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

use super::*;
use crate::models::IndexedFile;

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OTHER_MACHINE: &str = "0c9e2d41-8a7b-4f3c-b1d2-5e6f7a8b9c02";
const BOTH: Pending = Pending {
    limit: 50,
    vectors: true,
    graph: true,
};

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
         VALUES ($1, 'job-sync@example.invalid', 'fixture', 'fixture')",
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

/// Registers a project and selects it on `machine`, indexed `ago` seconds back.
fn project(conn: &mut Client, machine: &str, project_id: &str, root: &str, ago: i32) {
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1) ON CONFLICT DO NOTHING",
        &[&uuid(project_id)],
    )
    .expect("indexed project");
    conn.execute(
        "INSERT INTO code_indexed_project_states
            (machine_id, project_id, root_path, last_indexed_at)
         VALUES ($1, $2, $3, now() - make_interval(secs => $4::int))",
        &[&uuid(machine), &uuid(project_id), &root, &ago],
    )
    .expect("project state");
}

/// Writes one content version, indexed `ago` seconds back; returns its id.
fn version(
    conn: &mut Client,
    project_id: &str,
    path: &str,
    hash: &str,
    language: &str,
    ago: i32,
) -> String {
    let id = IndexedFile::make_id(project_id, path, hash);
    conn.execute(
        "INSERT INTO code_indexed_files
            (id, project_id, file_path, language, content_hash, indexed_at)
         VALUES ($1, $2, $3, $4, $5, now() - make_interval(secs => $6::int))",
        &[&uuid(&id), &uuid(project_id), &path, &language, &hash, &ago],
    )
    .expect("file version");
    id
}

/// Points `machine`'s state for the path at `hash`.
fn select(conn: &mut Client, machine: &str, project_id: &str, path: &str, hash: &str) {
    conn.execute(
        "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
         VALUES ($1, $2, $3, $4)",
        &[&uuid(machine), &uuid(project_id), &path, &hash],
    )
    .expect("file state");
}

/// Sets a version's sync flags and attempt ages (`None` leaves the stamp NULL).
fn stamp(
    conn: &mut Client,
    id: &str,
    vectors_synced: bool,
    vector_ago: Option<i32>,
    graph_synced: bool,
    graph_ago: Option<i32>,
) {
    conn.execute(
        "UPDATE code_indexed_files SET
            vectors_synced = $2,
            vector_sync_attempted_at = now() - make_interval(secs => $3::int),
            graph_synced = $4,
            graph_sync_attempted_at = now() - make_interval(secs => $5::int)
         WHERE id = $1",
        &[
            &uuid(id),
            &vectors_synced,
            &vector_ago,
            &graph_synced,
            &graph_ago,
        ],
    )
    .expect("stamp version");
}

/// `(vectors_synced, vector stamp set, graph_synced, graph stamp set)` of one version.
fn flags(conn: &mut Client, id: &str) -> (bool, bool, bool, bool) {
    let row = conn
        .query_one(
            "SELECT vectors_synced, vector_sync_attempted_at IS NOT NULL,
                    graph_synced, graph_sync_attempted_at IS NOT NULL
             FROM code_indexed_files WHERE id = $1",
            &[&uuid(id)],
        )
        .expect("version flags");
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

fn paths(files: &[SyncFile]) -> Vec<&str> {
    files.iter().map(|file| file.file_path.as_str()).collect()
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

#[test]
fn list_projects_reads_this_machine_newest_first_with_empty_roots_as_none() {
    let (_run, mut conn) = database();
    let (older, newer, rootless, foreign) = (new_id(), new_id(), new_id(), new_id());
    project(&mut conn, MACHINE, &older, "/src/older", 600);
    project(&mut conn, MACHINE, &newer, "~/src/newer", 10);
    project(&mut conn, MACHINE, &rootless, "", 300);
    project(&mut conn, OTHER_MACHINE, &foreign, "/src/foreign", 1);

    let projects = list_projects(&mut conn, MACHINE).expect("list projects");

    assert_eq!(
        projects,
        vec![
            SyncProject {
                id: newer,
                root_path: Some("~/src/newer".to_string())
            },
            SyncProject {
                id: rootless,
                root_path: None
            },
            SyncProject {
                id: older,
                root_path: Some("/src/older".to_string())
            },
        ]
    );
}

#[test]
fn pending_files_honor_the_cooloff_per_store() {
    let (_run, mut conn) = database();
    let id = new_id();
    project(&mut conn, MACHINE, &id, "/src/p", 0);
    version(&mut conn, &id, "fresh.rs", "h1", "rust", 50);
    let vector_cooling = version(&mut conn, &id, "vector_cooling.rs", "h2", "rust", 40);
    let vector_expired = version(&mut conn, &id, "vector_expired.rs", "h3", "rust", 30);
    let graph_cooling = version(&mut conn, &id, "graph_cooling.rs", "h4", "rust", 20);
    let synced = version(&mut conn, &id, "synced.rs", "h5", "rust", 10);
    for (path, hash) in [
        ("fresh.rs", "h1"),
        ("vector_cooling.rs", "h2"),
        ("vector_expired.rs", "h3"),
        ("graph_cooling.rs", "h4"),
        ("synced.rs", "h5"),
    ] {
        select(&mut conn, MACHINE, &id, path, hash);
    }
    stamp(&mut conn, &vector_cooling, false, Some(60), true, None);
    stamp(&mut conn, &vector_expired, false, Some(301), true, None);
    stamp(&mut conn, &graph_cooling, true, None, false, Some(60));
    stamp(&mut conn, &synced, true, Some(1), true, Some(1));

    let both = pending_files(&mut conn, MACHINE, &id, BOTH).expect("both stores");
    let vectors = pending_files(
        &mut conn,
        MACHINE,
        &id,
        Pending {
            graph: false,
            ..BOTH
        },
    )
    .expect("vectors only");
    let graph = pending_files(
        &mut conn,
        MACHINE,
        &id,
        Pending {
            vectors: false,
            ..BOTH
        },
    )
    .expect("graph only");
    let neither = pending_files(
        &mut conn,
        MACHINE,
        &id,
        Pending {
            vectors: false,
            graph: false,
            ..BOTH
        },
    )
    .expect("neither store");

    assert_eq!(paths(&both), ["fresh.rs", "vector_expired.rs"]);
    assert_eq!(paths(&vectors), ["fresh.rs", "vector_expired.rs"]);
    assert_eq!(paths(&graph), ["fresh.rs"]);
    assert!(neither.is_empty());
}

#[test]
fn pending_files_read_only_the_machines_current_versions_oldest_first_up_to_the_limit() {
    let (_run, mut conn) = database();
    let (id, other) = (new_id(), new_id());
    project(&mut conn, MACHINE, &id, "/src/p", 0);
    project(&mut conn, MACHINE, &other, "/src/q", 0);
    project(&mut conn, OTHER_MACHINE, &id, "/src/p", 0);
    version(&mut conn, &id, "a.rs", "old", "rust", 90);
    let current = version(&mut conn, &id, "a.rs", "new", "rust", 80);
    select(&mut conn, MACHINE, &id, "a.rs", "new");
    version(&mut conn, &id, "b.rs", "h", "python", 70);
    select(&mut conn, MACHINE, &id, "b.rs", "h");
    version(&mut conn, &id, "c.rs", "h", "go", 60);
    select(&mut conn, MACHINE, &id, "c.rs", "h");
    version(&mut conn, &id, "foreign.rs", "h", "rust", 100);
    select(&mut conn, OTHER_MACHINE, &id, "foreign.rs", "h");
    version(&mut conn, &other, "elsewhere.rs", "h", "rust", 100);
    select(&mut conn, MACHINE, &other, "elsewhere.rs", "h");

    let files = pending_files(&mut conn, MACHINE, &id, Pending { limit: 2, ..BOTH })
        .expect("pending files");

    assert_eq!(
        files,
        vec![
            SyncFile {
                id: current,
                file_path: "a.rs".to_string(),
                language: "rust".to_string(),
                vectors_synced: false,
                graph_synced: false,
            },
            SyncFile {
                id: IndexedFile::make_id(&id, "b.rs", "h"),
                file_path: "b.rs".to_string(),
                language: "python".to_string(),
                vectors_synced: false,
                graph_synced: false,
            },
        ]
    );
}

/// An overlay over `source` with `path` pinned at `hash`, which the source indexed.
fn pin(conn: &mut Client, overlay: &str, source: &str, path: &str, hash: &str) {
    conn.execute(
        "INSERT INTO code_overlay_pins
            (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
         VALUES ($1, $2, $3, $4, $5)",
        &[&uuid(MACHINE), &uuid(overlay), &path, &uuid(source), &hash],
    )
    .expect("overlay pin");
}

#[test]
fn pending_pins_are_moved_unshadowed_and_due_with_content_version_ids() {
    let (_run, mut conn) = database();
    let (source, overlay) = (new_id(), new_id());
    project(&mut conn, MACHINE, &source, "/src/parent", 0);
    project(&mut conn, MACHINE, &overlay, "/src/overlay", 0);
    for path in ["moved.rs", "current.rs", "shadowed.rs", "cooling.rs"] {
        version(&mut conn, &source, path, "pinned", "rust", 10);
        pin(&mut conn, &overlay, &source, path, "pinned");
    }
    version(&mut conn, &source, "moved.rs", "later", "rust", 5);
    select(&mut conn, MACHINE, &source, "moved.rs", "later");
    select(&mut conn, MACHINE, &source, "current.rs", "pinned");
    version(&mut conn, &overlay, "shadowed.rs", "own", "rust", 5);
    select(&mut conn, MACHINE, &overlay, "shadowed.rs", "own");
    conn.execute(
        "UPDATE code_overlay_pins SET vector_attempted_at = now(), graph_projected = true
         WHERE file_path = 'cooling.rs'",
        &[],
    )
    .expect("cool one pin");

    let pins = pending_pins(&mut conn, MACHINE, &overlay, BOTH).expect("pending pins");

    let moved = SyncFile {
        id: IndexedFile::make_id(&overlay, "moved.rs", "pinned"),
        file_path: "moved.rs".to_string(),
        language: String::new(),
        vectors_synced: false,
        graph_synced: false,
    };
    assert_eq!(
        pins,
        vec![SyncPin {
            file: moved,
            vectors: true,
            graph: true,
        }]
    );
}

#[test]
fn pending_pins_report_only_the_requested_due_stores() {
    let (_run, mut conn) = database();
    let (source, overlay) = (new_id(), new_id());
    project(&mut conn, MACHINE, &source, "/src/parent", 0);
    project(&mut conn, MACHINE, &overlay, "/src/overlay", 0);
    for path in ["graph_due.rs", "vector_due.rs"] {
        version(&mut conn, &source, path, "pinned", "rust", 10);
        pin(&mut conn, &overlay, &source, path, "pinned");
    }
    conn.execute(
        "UPDATE code_overlay_pins SET vector_projected = true WHERE file_path = 'graph_due.rs'",
        &[],
    )
    .expect("vector projected");
    conn.execute(
        "UPDATE code_overlay_pins SET graph_attempted_at = now() - make_interval(secs => 60)
         WHERE file_path = 'vector_due.rs'",
        &[],
    )
    .expect("graph cooling");

    let graph_only = pending_pins(
        &mut conn,
        MACHINE,
        &overlay,
        Pending {
            vectors: false,
            ..BOTH
        },
    )
    .expect("graph pins");
    let both = pending_pins(&mut conn, MACHINE, &overlay, BOTH).expect("both pins");
    let neither = pending_pins(
        &mut conn,
        MACHINE,
        &overlay,
        Pending {
            vectors: false,
            graph: false,
            ..BOTH
        },
    )
    .expect("no pins");

    let due = |pins: &[SyncPin]| -> Vec<(String, bool, bool)> {
        pins.iter()
            .map(|pin| (pin.file.file_path.clone(), pin.vectors, pin.graph))
            .collect()
    };
    assert_eq!(
        due(&graph_only),
        [("graph_due.rs".to_string(), false, true)]
    );
    assert_eq!(
        due(&both),
        [
            ("graph_due.rs".to_string(), false, true),
            ("vector_due.rs".to_string(), true, false),
        ]
    );
    assert!(neither.is_empty());
}

#[test]
fn get_file_reads_the_machines_current_version() {
    let (_run, mut conn) = database();
    let id = new_id();
    project(&mut conn, MACHINE, &id, "/src/p", 0);
    project(&mut conn, OTHER_MACHINE, &id, "/src/p", 0);
    version(&mut conn, &id, "a.rs", "old", "rust", 20);
    let current = version(&mut conn, &id, "a.rs", "new", "rust", 10);
    select(&mut conn, MACHINE, &id, "a.rs", "new");
    stamp(&mut conn, &current, true, Some(1), false, None);
    version(&mut conn, &id, "foreign.rs", "h", "rust", 10);
    select(&mut conn, OTHER_MACHINE, &id, "foreign.rs", "h");

    let found = get_file(&mut conn, MACHINE, &id, "a.rs").expect("get file");
    let foreign = get_file(&mut conn, MACHINE, &id, "foreign.rs").expect("foreign file");
    let missing = get_file(&mut conn, MACHINE, &id, "missing.rs").expect("missing file");

    assert_eq!(
        found,
        Some(SyncFile {
            id: current,
            file_path: "a.rs".to_string(),
            language: "rust".to_string(),
            vectors_synced: true,
            graph_synced: false,
        })
    );
    assert_eq!(foreign, None);
    assert_eq!(missing, None);
}

#[test]
fn attempt_stamps_clear_the_synced_flag_and_report_an_unknown_id() {
    let (_run, mut conn) = database();
    let id = new_id();
    project(&mut conn, MACHINE, &id, "/src/p", 0);
    let file = version(&mut conn, &id, "a.rs", "h", "rust", 10);
    stamp(&mut conn, &file, true, None, true, None);
    let unknown = new_id();

    assert!(mark_vector_attempted(&mut conn, &file).expect("vector attempt"));
    assert_eq!(flags(&mut conn, &file), (false, true, true, false));
    assert!(mark_graph_attempted(&mut conn, &file).expect("graph attempt"));
    assert_eq!(flags(&mut conn, &file), (false, true, false, true));
    assert!(!mark_vector_attempted(&mut conn, &unknown).expect("unknown vector"));
    assert!(!mark_graph_attempted(&mut conn, &unknown).expect("unknown graph"));
}

#[test]
fn requeue_clears_the_stamp_only_while_unsynced() {
    let (_run, mut conn) = database();
    let id = new_id();
    project(&mut conn, MACHINE, &id, "/src/p", 0);
    let unsynced = version(&mut conn, &id, "a.rs", "h", "rust", 10);
    stamp(&mut conn, &unsynced, false, Some(5), false, Some(5));
    let synced = version(&mut conn, &id, "b.rs", "h", "rust", 10);
    stamp(&mut conn, &synced, true, Some(5), true, Some(5));

    assert!(requeue_vector(&mut conn, &unsynced).expect("requeue vector"));
    assert!(requeue_graph(&mut conn, &unsynced).expect("requeue graph"));
    assert!(!requeue_vector(&mut conn, &synced).expect("synced vector"));
    assert!(!requeue_graph(&mut conn, &synced).expect("synced graph"));

    assert_eq!(flags(&mut conn, &unsynced), (false, false, false, false));
    assert_eq!(flags(&mut conn, &synced), (true, true, true, true));
}

#[test]
fn mark_graph_synced_holds_while_the_language_is_unchanged() {
    let (_run, mut conn) = database();
    let id = new_id();
    project(&mut conn, MACHINE, &id, "/src/p", 0);
    let file = version(&mut conn, &id, "notes.md", "h", "markdown", 10);

    assert!(!mark_graph_synced(&mut conn, &file, "text").expect("language changed"));
    assert_eq!(flags(&mut conn, &file), (false, false, false, false));
    assert!(mark_graph_synced(&mut conn, &file, "markdown").expect("language held"));
    assert_eq!(flags(&mut conn, &file), (false, false, true, true));
}

#[test]
fn purge_drops_only_this_machines_selector_for_the_project() {
    let (_run, mut conn) = database();
    let (gone, kept) = (new_id(), new_id());
    project(&mut conn, MACHINE, &gone, "/src/gone", 0);
    project(&mut conn, OTHER_MACHINE, &gone, "/src/gone", 0);
    project(&mut conn, MACHINE, &kept, "/src/kept", 0);
    let file = version(&mut conn, &gone, "a.rs", "h", "rust", 10);
    select(&mut conn, MACHINE, &gone, "a.rs", "h");

    assert_eq!(purge_project(&mut conn, MACHINE, &gone).expect("purge"), 1);

    let selectors: Vec<(String, String)> = conn
        .query(
            "SELECT machine_id::text, project_id::text FROM code_indexed_project_states
             ORDER BY machine_id, project_id",
            &[],
        )
        .expect("selectors")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let mut expected = vec![
        (OTHER_MACHINE.to_string(), gone.clone()),
        (MACHINE.to_string(), kept),
    ];
    expected.sort();
    assert_eq!(selectors, expected);
    assert_eq!(flags(&mut conn, &file), (false, false, false, false));
    assert!(
        list_projects(&mut conn, MACHINE)
            .expect("list")
            .iter()
            .all(|p| p.id != gone)
    );
}

#[test]
fn sync_hub_keeps_its_connection_and_reconnects_after_a_failed_statement() {
    let (run, _conn) = database();
    let hub = SyncHub::new(run.url(), MACHINE);
    let backend = |hub: &SyncHub| -> i32 {
        hub.with(|conn, machine| {
            assert_eq!(machine, MACHINE);
            Ok(conn.query_one("SELECT pg_backend_pid()", &[])?.get(0))
        })
        .expect("backend pid")
    };

    let first = backend(&hub);
    let kept = backend(&hub);
    let failed = hub.with(|conn, _| {
        conn.execute("SELECT * FROM no_such_sync_table", &[])?;
        Ok(())
    });
    let reopened = backend(&hub);

    assert_eq!(first, kept);
    assert!(matches!(failed, Err(HubError::Statement(_))));
    assert_ne!(kept, reopened);
}

#[test]
fn sync_hub_reports_an_unreachable_hub_as_a_connect_failure() {
    let hub = SyncHub::new("postgresql://sync:pw@127.0.0.1:1/none", MACHINE);

    let outcome = hub.with(|_, _| Ok(()));

    assert!(matches!(outcome, Err(HubError::Connect(_))));
}
