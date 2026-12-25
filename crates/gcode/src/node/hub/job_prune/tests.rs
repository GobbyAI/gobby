use std::path::Path;
use std::sync::mpsc;

use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

use super::*;

const MACHINE: &str = "a2455878-b6d4-459a-a62f-46bde6b94965";
const DEPLOYMENT: &str = "0123456789abcdef";

fn run_database() -> RunDatabase {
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
    run
}

fn hub() -> PruneHub<'static> {
    PruneHub {
        machine_id: MACHINE,
        falkor: None,
        qdrant: None,
        indexing: IndexingConfig::default(),
    }
}

#[test]
fn the_global_lock_skips_or_waits() {
    let run = run_database();
    let database_url = run.url();
    let guard = enter(PruneEntry::Wait).expect("hold global prune lock");
    assert!(
        prune_all(database_url, &hub(), 1, PruneEntry::Skip, false)
            .expect("scheduled entry checks the held lock")
            .is_none()
    );
    assert!(
        prune_scheduled(
            database_url,
            &hub(),
            1,
            &WriteFence::new(DEPLOYMENT, 2),
            || false
        )
        .expect("scheduled prune shares the operator gate")
        .is_none()
    );

    std::thread::scope(|scope| {
        let (started, ready) = mpsc::channel();
        let waiting = scope.spawn(move || {
            started.send(()).expect("notify that waiter started");
            prune_all(database_url, &hub(), 1, PruneEntry::Wait, false)
        });
        ready.recv().expect("waiter started");
        let finished_while_held = waiting.is_finished();
        drop(guard);
        let outcome = waiting
            .join()
            .expect("waiter joined")
            .expect("prune succeeds")
            .expect("operator obtains the released lock");
        assert!(
            !finished_while_held,
            "operator finished with lock still held"
        );
        assert!(outcome.completed.is_empty());
        assert!(outcome.failed.is_empty());
        assert!(outcome.skipped.is_empty());
    });
}

fn seed_checkout(conn: &mut Client, root: &Path) -> String {
    conn.execute(
        "WITH owner AS (
            INSERT INTO users (id, email, name, password_hash)
            VALUES (gen_random_uuid(), 'prune-core@example.invalid', 'Fixture user', 'unused') RETURNING id
         ) INSERT INTO machines (id, hostname, owner_user_id)
           SELECT $1::text::uuid, 'prune-core-fixture', id FROM owner",
        &[&MACHINE],
    ).expect("hub machine");
    seed_project(conn, root)
}

fn seed_project(conn: &mut Client, root: &Path) -> String {
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .status()
            .expect("initialize fixture checkout")
            .success()
    );
    let project: String = conn
        .query_one(
            "INSERT INTO projects (id, name)
         VALUES (gen_random_uuid(), 'prune core fixture ' || gen_random_uuid()::text)
         RETURNING id::text",
            &[],
        )
        .expect("registry project")
        .get(0);
    std::fs::create_dir(root.join(".gobby")).expect("metadata directory");
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": project}).to_string(),
    )
    .expect("checkout marker");
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid)",
        &[&project],
    )
    .expect("index project");
    conn.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[
            &MACHINE,
            &project,
            &root.to_str().expect("fixture checkout path"),
        ],
    )
    .expect("hub selector");
    project
}

#[test]
fn active_projects_prune_content_by_retention() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let project = seed_checkout(&mut conn, root.path());
    conn.execute(
        "INSERT INTO code_indexed_files
            (id, project_id, file_path, language, content_hash, graph_synced, vectors_synced,
             indexed_at, last_referenced_at)
         VALUES
            (gen_random_uuid(), $1::text::uuid, 'old.py', 'python', 'old', false, false,
             now() - interval '3 days', now() - interval '3 days'),
            (gen_random_uuid(), $1::text::uuid, 'recent.py', 'python', 'recent', false, false, now(), now()),
            (gen_random_uuid(), $1::text::uuid, 'kept.py', 'python', 'kept', true, true,
             now() - interval '3 days', now() - interval '3 days')",
        &[&project],
    ).expect("content versions");
    conn.execute(
        "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
         VALUES ($1::text::uuid, $2::text::uuid, 'kept.py', 'kept')",
        &[&MACHINE, &project],
    )
    .expect("referenced version");

    let outcome = prune_all(run.url(), &hub(), 2, PruneEntry::Wait, false)
        .expect("prune succeeds")
        .expect("operator outcome");
    let hashes: Vec<String> = conn.query(
        "SELECT content_hash FROM code_indexed_files WHERE project_id = $1::text::uuid ORDER BY content_hash",
        &[&project],
    ).expect("remaining content").iter().map(|row| row.get(0)).collect();
    assert_eq!(outcome.completed, [project]);
    assert!(outcome.failed.is_empty());
    assert!(outcome.skipped.is_empty());
    assert_eq!(hashes, ["kept", "recent"]);
}

#[test]
fn scheduled_prune_matches_operator_retention_only_under_its_active_lease() {
    use gobby_core::write_fence::sync::GuardedError;

    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let project = seed_checkout(&mut conn, root.path());
    seed_lease(&mut conn);
    conn.execute(
        "INSERT INTO code_indexed_files
            (id, project_id, file_path, language, content_hash, graph_synced, vectors_synced,
             indexed_at, last_referenced_at)
         VALUES
            (gen_random_uuid(), $1::text::uuid, 'old.py', 'python', 'old', false, false,
             now() - interval '3 days', now() - interval '3 days'),
            (gen_random_uuid(), $1::text::uuid, 'recent.py', 'python', 'recent', false, false, now(), now())",
        &[&project],
    )
    .expect("content versions");
    let hashes = |conn: &mut Client| -> Vec<String> {
        conn.query(
            "SELECT content_hash FROM code_indexed_files
             WHERE project_id = $1::text::uuid ORDER BY content_hash",
            &[&project],
        )
        .expect("remaining content")
        .iter()
        .map(|row| row.get(0))
        .collect()
    };

    let stale = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 1),
        || false,
    );
    assert_eq!(
        hashes(&mut conn),
        ["old", "recent"],
        "stale prune deleted content"
    );
    assert!(
        matches!(stale, Err(ref error) if matches!(error.downcast_ref::<GuardedError>(), Some(GuardedError::Stale(_)))),
        "stale authority must refuse: {stale:?}"
    );

    let outcome = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 2),
        || false,
    )
    .expect("scheduled prune succeeds")
    .expect("scheduled prune ran");
    assert_eq!(outcome.completed, std::slice::from_ref(&project));
    assert!(outcome.failed.is_empty());
    assert!(outcome.skipped.is_empty());
    assert_eq!(hashes(&mut conn), ["recent"]);
}

fn seed_lease(conn: &mut Client) {
    conn.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 2, 'fixture-secret')",
        &[&DEPLOYMENT],
    )
    .expect("seed current lease epoch");
}

fn seed_prunable_versions(conn: &mut Client, first: &Path, second: &Path) {
    let first = seed_checkout(conn, first);
    let second = seed_project(conn, second);
    conn.execute(
        "INSERT INTO code_indexed_files
            (id, project_id, file_path, language, content_hash, graph_synced, vectors_synced,
             indexed_at, last_referenced_at)
         SELECT gen_random_uuid(), project_id, 'old.py', 'python', 'old', false, false,
                now() - interval '3 days', now() - interval '3 days'
         FROM unnest(ARRAY[$1::text::uuid, $2::text::uuid]) AS retired(project_id)",
        &[&first, &second],
    )
    .expect("one retired version per project");
}

fn retired_versions(conn: &mut Client) -> i64 {
    conn.query_one("SELECT count(*) FROM code_indexed_files", &[])
        .expect("read fixture content count")
        .get(0)
}

#[test]
fn scheduled_prune_stops_before_a_second_projects_effects() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let first = tempfile::tempdir().expect("first fixture checkout");
    let second = tempfile::tempdir().expect("second fixture checkout");
    seed_prunable_versions(&mut conn, first.path(), second.path());
    seed_lease(&mut conn);

    let result = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 2),
        || retired_versions(&mut conn) == 1,
    );
    assert_eq!(retired_versions(&mut conn), 1);
    assert!(matches!(result, Ok(None)), "stopped pass: {result:?}");
}

#[test]
fn scheduled_prune_rechecks_lease_before_its_next_effect() {
    use gobby_core::write_fence::sync::GuardedError;

    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let first = tempfile::tempdir().expect("first fixture checkout");
    let second = tempfile::tempdir().expect("second fixture checkout");
    seed_prunable_versions(&mut conn, first.path(), second.path());
    seed_lease(&mut conn);

    let mut revoked = false;
    let result = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 2),
        || {
            if !revoked && retired_versions(&mut conn) == 1 {
                conn.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 3 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                )
                .expect("advance the fixture lease epoch");
                revoked = true;
            }
            false
        },
    );
    assert_eq!(
        retired_versions(&mut conn),
        1,
        "second effect was not guarded"
    );
    assert!(
        revoked,
        "the fixture must advance the lease after one effect"
    );
    assert!(
        matches!(result, Err(ref error) if matches!(error.downcast_ref::<GuardedError>(), Some(GuardedError::Stale(_)))),
        "the next effect must refuse the old lease: {result:?}"
    );
}

#[test]
fn scheduled_prune_preserves_selectors_and_cleanup_ledger_on_stale_lease() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let registered = seed_checkout(&mut conn, root.path());
    let unregistered = Uuid::new_v4();
    let machine = db::id_param(MACHINE).expect("hub machine");
    let missing = root.path().join("missing");
    let path = missing.to_str().expect("fixture root");
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1)",
        &[&unregistered],
    )
    .expect("unregistered index");
    conn.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1, $2, $3)",
        &[&machine, &unregistered, &path],
    )
    .expect("unregistered selector");
    conn.execute(
        "UPDATE code_indexed_project_states SET root_path = $1 WHERE project_id = $2::text::uuid",
        &[&path, &registered],
    )
    .expect("missing registered root");
    seed_lease(&mut conn);

    let result = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 1),
        || false,
    );
    let counts = conn
        .query_one(
            "SELECT (SELECT count(*) FROM code_indexed_project_states),
                    (SELECT count(*) FROM code_indexed_projects),
                    (SELECT count(*) FROM code_index_projection_cleanup_pending),
                    (SELECT count(*) FROM code_index_prune_dirty_projects)",
            &[],
        )
        .expect("read selector and retry state");
    assert_eq!(
        (
            counts.get::<_, i64>(0),
            counts.get::<_, i64>(1),
            counts.get::<_, i64>(2),
            counts.get::<_, i64>(3)
        ),
        (2, 2, 0, 0)
    );
    assert!(result.is_err(), "stale reconciliation must fail closed");
}

#[test]
fn scheduled_prune_stops_after_vector_count_and_retries() {
    assert_eq!(
        check_vector_interruption(false),
        ["count", "count", "delete"]
    );
}

#[test]
fn scheduled_prune_rejects_lease_rotation_after_vector_count_and_retries() {
    assert_eq!(
        check_vector_interruption(true),
        ["count", "count", "delete"]
    );
}

fn check_vector_interruption(revoke: bool) -> Vec<&'static str> {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::projection::sync::tests::serial_db::respond;
    use crate::vector::code_symbols::tests::{accept_with_timeout, read_http_request};

    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    seed_checkout(&mut conn, root.path());
    seed_lease(&mut conn);
    let orphan = Uuid::new_v4();
    let machine = db::id_param(MACHINE).expect("hub machine");
    conn.execute(
        "WITH orphan AS (INSERT INTO code_indexed_projects (id) VALUES ($1) RETURNING id)
         INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         SELECT $2, id, $3 FROM orphan",
        &[
            &orphan,
            &machine,
            &root.path().join("missing").to_str().expect("missing root"),
        ],
    )
    .expect("unregistered project with a missing checkout");
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback vector service");
    listener.set_nonblocking(true).expect("bounded accepts");
    let mut hub = hub();
    hub.qdrant = Some(QdrantConfig {
        url: Some(format!(
            "http://{}",
            listener.local_addr().expect("service address")
        )),
        api_key: None,
    });
    let counted = AtomicBool::new(false);
    let deleted = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let service = scope.spawn(|| {
            let mut lease = connect_readwrite_without_grant(run.url()).expect("lease writer");
            let mut requests = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done.load(Ordering::Acquire) && Instant::now() < deadline {
                let Ok(mut stream) = accept_with_timeout(&listener, Duration::from_millis(100)) else {
                    continue;
                };
                let request = read_http_request(&mut stream);
                assert!(request.contains(&orphan.to_string()));
                if request.contains("/points/count ") {
                    requests.push("count");
                    if !counted.swap(true, Ordering::AcqRel) && revoke {
                        lease.execute(
                            "UPDATE deployment_runtime SET fencing_epoch = 3 WHERE deployment_token = $1",
                            &[&DEPLOYMENT],
                        ).expect("rotate the epoch while the count is in flight");
                    }
                    respond(&mut stream, json!({"result": {"count": 1}}));
                } else {
                    assert!(request.contains("/points/delete?wait=true "));
                    requests.push("delete");
                    deleted.store(true, Ordering::Release);
                    respond(&mut stream, json!({"status": "ok"}));
                }
            }
            requests
        });
        let first = prune_scheduled(run.url(), &hub, 2, &WriteFence::new(DEPLOYMENT, 2), || {
            !revoke && counted.load(Ordering::Acquire)
        });
        let premature_delete = deleted.load(Ordering::Acquire);
        let retained: bool = conn
            .query_one(
                "SELECT EXISTS (SELECT FROM code_indexed_project_states WHERE project_id = $1)",
                &[&orphan],
            )
            .expect("read interrupted selector")
            .get(0);
        let epoch = if revoke { 3 } else { 2 };
        let retry = prune_scheduled(
            run.url(),
            &hub,
            2,
            &WriteFence::new(DEPLOYMENT, epoch),
            || false,
        );
        done.store(true, Ordering::Release);
        let requests = service.join().expect("vector service");
        assert!(!premature_delete, "interrupted pass sent a vector delete");
        assert!(retained);
        if revoke {
            assert!(matches!(
                first
                    .expect_err("stale pass")
                    .downcast_ref::<sync::GuardedError>(),
                Some(sync::GuardedError::Stale(_))
            ));
        } else {
            assert!(first.expect("stopped pass").is_none());
        }
        let outcome = retry.expect("retry").expect("retry ran");
        assert!(outcome.completed.contains(&orphan.to_string()));
        let remaining: bool = conn
            .query_one(
                "SELECT EXISTS (SELECT FROM code_indexed_project_states WHERE project_id = $1)",
                &[&orphan],
            )
            .expect("read completed selector")
            .get(0);
        assert!(!remaining);
        requests
    })
}

#[test]
fn scheduled_graph_reset_checks_the_lease_inside_the_write() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let other = tempfile::tempdir().expect("second fixture checkout");
    seed_prunable_versions(&mut conn, root.path(), other.path());
    seed_lease(&mut conn);
    let machine = db::id_param(MACHINE).expect("hub machine");
    let project = snapshot_projects(&mut conn, machine)
        .expect("indexed projects")
        .remove(0);
    let ctx = hub().context(run.url(), &project);
    conn.execute(
        "WITH synced AS (
             UPDATE code_indexed_files SET graph_synced = true WHERE project_id = $1
             RETURNING project_id, file_path, content_hash
         )
         INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
         SELECT $2, project_id, file_path, content_hash FROM synced",
        &[&project.id, &machine],
    )
    .expect("seed current synced graph");
    let fence = WriteFence::new(DEPLOYMENT, 2);
    let mut stop = || false;
    let mut guard = PruneGuard::Scheduled {
        fence: &fence,
        should_stop: &mut stop,
    };
    guard
        .before_remote(&mut conn)
        .expect("active before graph operation");
    conn.execute(
        "UPDATE deployment_runtime SET fencing_epoch = 3 WHERE deployment_token = $1",
        &[&DEPLOYMENT],
    )
    .expect("rotate lease before graph reset");
    let result = crate::commands::graph::reset_scheduled_graph_index(&ctx, &mut conn, &mut guard);
    assert!(matches!(
        result
            .expect_err("stale graph reset")
            .downcast_ref::<sync::GuardedError>(),
        Some(sync::GuardedError::Stale(_))
    ));
    let synced: bool = conn
        .query_one(
            "SELECT graph_synced FROM code_indexed_files WHERE project_id = $1",
            &[&project.id],
        )
        .expect("graph sync state")
        .get(0);
    assert!(synced);
    let current = WriteFence::new(DEPLOYMENT, 3);
    let mut guard = PruneGuard::Scheduled {
        fence: &current,
        should_stop: &mut stop,
    };
    assert_eq!(
        crate::commands::graph::reset_scheduled_graph_index(&ctx, &mut conn, &mut guard)
            .expect("current graph reset"),
        1
    );
}

#[test]
fn scheduled_prune_stops_between_cleanup_ledger_and_dirty_retry() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let project = seed_checkout(&mut conn, root.path());
    seed_lease(&mut conn);
    conn.execute(
        "UPDATE code_indexed_project_states SET root_path = $1 WHERE project_id = $2::text::uuid",
        &[
            &root.path().join("missing").to_str().expect("missing path"),
            &project,
        ],
    )
    .expect("missing registered root");
    let mut stopped = false;
    let result = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 2),
        || {
            stopped = conn
                .query_one(
                    "SELECT EXISTS (SELECT FROM code_index_projection_cleanup_pending)",
                    &[],
                )
                .expect("cleanup ledger")
                .get(0);
            stopped
        },
    )
    .expect("stop at retry boundary");
    assert!(stopped && result.is_none());
    let retry: bool = conn
        .query_one(
            "SELECT EXISTS (SELECT FROM code_index_prune_dirty_projects)",
            &[],
        )
        .expect("dirty retry state")
        .get(0);
    assert!(!retry);
}

#[test]
fn scheduled_prune_checks_authority_before_clearing_dirty_state() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let project = seed_checkout(&mut conn, root.path());
    seed_lease(&mut conn);
    conn.execute(
        "INSERT INTO code_index_prune_dirty_projects (machine_id, project_id, root_path, reason)
         VALUES ($1::text::uuid, $2::text::uuid, $3, 'operator_prune_failed')",
        &[
            &MACHINE,
            &project,
            &root.path().to_str().expect("fixture path"),
        ],
    )
    .expect("seed dirty row");
    let result = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 1),
        || false,
    );
    let dirty = conn
        .query_one("SELECT count(*) FROM code_index_prune_dirty_projects", &[])
        .expect("remaining dirty state")
        .get::<_, i64>(0);
    assert_eq!(dirty, 1);
    assert!(result.is_err(), "stale cleanup must fail closed");
}

#[test]
fn prune_all_defers_skips_and_ignores_foreign_rows() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let pending = seed_checkout(&mut conn, root.path());
    conn.execute(
        "INSERT INTO code_indexed_files
            (id, project_id, file_path, language, content_hash, graph_synced, vectors_synced,
             graph_sync_attempted_at, indexed_at, last_referenced_at)
         VALUES
            (gen_random_uuid(), $1::text::uuid, 'pending.py', 'python', 'pending', false, true,
             now() - interval '1 day', now() - interval '1 day', now() - interval '1 day'),
            (gen_random_uuid(), $1::text::uuid, 'old.py', 'python', 'old', false, false,
             NULL, now() - interval '3 days', now() - interval '3 days')",
        &[&pending],
    )
    .expect("seed pending and old versions");
    conn.execute(
        "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
         VALUES ($1::text::uuid, $2::text::uuid, 'pending.py', 'pending')",
        &[&MACHINE, &pending],
    )
    .expect("select pending version");

    let foreign_machine = Uuid::new_v4();
    conn.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         SELECT $1, 'prune-foreign', owner_user_id FROM machines WHERE id = $2::text::uuid",
        &[&foreign_machine, &MACHINE],
    )
    .expect("seed foreign machine");
    let machine = db::id_param(MACHINE).expect("hub machine id");
    let empty = Uuid::new_v4();
    let unregistered = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let deleted = Uuid::new_v4();
    let missing = root.path().join("missing");
    let missing = missing.to_str().expect("UTF-8 checkout path");
    conn.execute(
        "INSERT INTO projects (id, name, deleted_at) VALUES ($1, 'soft-deleted', now())",
        &[&deleted],
    )
    .expect("seed soft-deleted registry row");
    for (machine, project, root) in [
        (machine, empty, ""),
        (machine, unregistered, missing),
        (foreign_machine, foreign, missing),
        (foreign_machine, deleted, missing),
    ] {
        conn.execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1)",
            &[&project],
        )
        .expect("seed indexed project");
        conn.execute(
            "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
            &[&machine, &project, &root],
        )
        .expect("seed project selector");
    }
    let mut lock_conn = connect_readwrite_without_grant(run.url()).expect("lock session");
    let mut lock = lock_conn.transaction().expect("lock transaction");
    lock.query_one(
        "SELECT pg_advisory_xact_lock($1)",
        &[&index_lock::project_lock_key(&deleted.to_string())],
    )
    .expect("hold the deleted project lock");

    let mut outcome = prune_all(run.url(), &hub(), 1, PruneEntry::Wait, false)
        .expect("prune succeeds")
        .expect("operator outcome");
    outcome.completed.sort();
    let mut completed = vec![pending.clone(), unregistered.to_string()];
    completed.sort();
    assert_eq!(outcome.completed, completed);
    assert!(outcome.failed.is_empty());
    assert_eq!(outcome.skipped.len(), 2);
    assert!(
        outcome
            .skipped
            .contains(&json!({"project_id": empty.to_string(), "reason": "missing_root"}))
    );
    assert!(
        outcome
            .skipped
            .contains(&json!({"project_id": deleted.to_string(), "reason": "skipped_locked"}))
    );

    let remaining: Vec<Uuid> = conn
        .query("SELECT project_id FROM code_indexed_project_states", &[])
        .expect("remaining selectors")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(remaining.contains(&foreign));
    assert!(remaining.contains(&deleted));
    assert!(!remaining.contains(&unregistered));
    assert!(conn.query_opt(
        "SELECT 1 FROM code_indexed_files WHERE project_id = $1::text::uuid AND content_hash = 'old'", &[&pending],
    ).expect("deferred content").is_some());
}
