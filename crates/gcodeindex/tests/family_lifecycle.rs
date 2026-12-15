mod support;

use axum::Router;
use axum::http::{Method, StatusCode};
use gobby_core::family::FamilyContext;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::RouteFamily;
use gobby_test_support::falkor_store::isolated_falkor;
use serde_json::{Value, json};

use support::projection::Projection;
use support::{
    FOREIGN, FOREIGN_PROJECT, Fixture, PROJECT, admitted_get, answer, answer_request, family,
    recorded_case, runtime,
};

const GRAPH: &str = "/api/code-index/graph";
const CLEAR_OK: &str = include_str!("../../../tests/contracts/v3/code_index_graph_clear_ok.json");
const REBUILD_OK: &str =
    include_str!("../../../tests/contracts/v3/code_index_graph_rebuild_ok.json");

async fn post(router: &mut Router, uri: &str) -> (StatusCode, Value) {
    let mut request = admitted_get(uri);
    *request.method_mut() = Method::POST;
    answer_request(router, request).await
}

#[test]
fn lifecycle_routes_follow_python_order_and_bodies() {
    let fixture = Fixture::new();
    let enabled = fixture.router(true);
    let graph_disabled = fixture.router(false);
    let index_unavailable = family().router().with_state(FamilyContext::unconfigured());
    let runtime = runtime();
    for operation in ["clear", "rebuild"] {
        let uri = format!("{GRAPH}/{operation}");
        let known = format!("{uri}?project_id={PROJECT}");
        let foreign = format!("{uri}?project_id={FOREIGN_PROJECT}");
        let foreign_detail = format!("Code index project not found: {FOREIGN_PROJECT}");
        let cases = [
            (
                &index_unavailable,
                uri.as_str(),
                StatusCode::SERVICE_UNAVAILABLE,
                "Code indexer not available",
            ),
            (
                &graph_disabled,
                uri.as_str(),
                StatusCode::BAD_REQUEST,
                "project_id is required",
            ),
            (
                &graph_disabled,
                known.as_str(),
                StatusCode::SERVICE_UNAVAILABLE,
                "Code graph not available",
            ),
            (
                &enabled,
                foreign.as_str(),
                StatusCode::NOT_FOUND,
                foreign_detail.as_str(),
            ),
        ];
        for (router, uri, status, message) in cases {
            let mut router = router.clone();
            assert_eq!(
                runtime.block_on(post(&mut router, uri)),
                (status, json!({"detail": message})),
                "{uri}"
            );
        }
    }
}

#[test]
fn clear_marks_project_files_pending_and_preserves_other_projects() {
    let Some(falkor) = isolated_falkor().expect("Falkor test guard") else {
        eprintln!("lifecycle projection checks require GOBBY_TEST_FALKOR_PASSWORD");
        return;
    };
    let fixture = Fixture::new();
    let project = fixture.projected_checkout(&falkor);
    let other = PROJECT.to_owned();
    let _target_projection = Projection::new(&project, falkor.clone());
    let _other_projection = Projection::new(&other, falkor);
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    conn.execute(
        "INSERT INTO code_indexed_files (id, project_id, file_path, language, content_hash)
         SELECT gen_random_uuid(), $1::text::uuid, file_path, language, content_hash
         FROM code_indexed_files WHERE project_id = $2::text::uuid",
        &[&other, &project],
    )
    .expect("seed unrelated project versions");
    conn.execute(
        "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
         SELECT machine_id, $1::text::uuid, file_path, content_hash
         FROM code_indexed_file_states WHERE project_id = $2::text::uuid",
        &[&other, &project],
    )
    .expect("select unrelated project versions");
    conn.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, '/fixture/foreign-checkout')",
        &[&FOREIGN, &project],
    )
    .expect("seed a foreign selector for the same project");
    conn.execute(
        "INSERT INTO code_indexed_files (id, project_id, file_path, language, content_hash)
         VALUES (gen_random_uuid(), $1::text::uuid, 'main.py', 'python', 'foreign-main')",
        &[&project],
    )
    .expect("seed a second machine's distinct version");
    conn.execute(
        "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
         VALUES ($1::text::uuid, $2::text::uuid, 'main.py', 'foreign-main')",
        &[&FOREIGN, &project],
    )
    .expect("make the foreign version live");
    conn.execute(
        "UPDATE code_indexed_files SET graph_synced = true, graph_sync_attempted_at = NOW()
         WHERE project_id IN ($1::text::uuid, $2::text::uuid)",
        &[&project, &other],
    )
    .expect("start with synced active versions");

    let runtime = runtime();
    let mut router = fixture.router(true);
    let target_overview = format!("{GRAPH}?project_id={project}");
    let other_overview = format!("{GRAPH}?project_id={other}");
    let (status, before) = runtime.block_on(answer(&mut router, &target_overview));
    assert_eq!(status, StatusCode::OK);
    assert!(
        !before["nodes"]
            .as_array()
            .expect("target graph nodes")
            .is_empty()
    );
    let other_before = runtime.block_on(answer(&mut router, &other_overview));
    assert_eq!(other_before.0, StatusCode::OK);
    assert!(
        !other_before.1["nodes"]
            .as_array()
            .expect("other graph nodes")
            .is_empty()
    );

    let (uri, status, mut payload) = recorded_case(CLEAR_OK);
    let uri = uri.replace(PROJECT, &project);
    payload["project_id"] = json!(project);
    payload["files_marked_pending"] = json!(3);
    payload["summary"] = json!("marked 3 files pending and cleared graph projection");
    assert_eq!(
        runtime.block_on(post(&mut router, &uri)),
        (status, payload),
        "{uri}"
    );

    let rows = conn
        .query(
            "SELECT project_id::text, content_hash, graph_synced, graph_sync_attempted_at IS NULL
         FROM code_indexed_files WHERE project_id IN ($1::text::uuid, $2::text::uuid)
         ORDER BY project_id, content_hash",
            &[&project, &other],
        )
        .expect("read version states after clear");
    let mut states: Vec<(String, String, bool, bool)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    states.sort();
    let mut expected = vec![
        (project.clone(), "foreign-main".to_owned(), false, true),
        (project.clone(), "main.py".to_owned(), false, true),
        (project.clone(), "util.py".to_owned(), false, true),
        (other.clone(), "main.py".to_owned(), true, false),
        (other.clone(), "util.py".to_owned(), true, false),
    ];
    expected.sort();
    assert_eq!(states, expected);
    assert_eq!(
        runtime.block_on(answer(&mut router, &target_overview)),
        (StatusCode::OK, json!({"nodes": [], "links": []})),
    );
    assert_eq!(
        runtime.block_on(answer(&mut router, &other_overview)),
        other_before
    );
}

#[test]
fn rebuild_returns_the_cli_payload_and_400_on_failure() {
    let Some(falkor) = isolated_falkor().expect("Falkor test guard") else {
        eprintln!("lifecycle projection checks require GOBBY_TEST_FALKOR_PASSWORD");
        return;
    };
    let fixture = Fixture::new();
    assert!(
        fixture.database().name().is_some(),
        "DDL requires an ephemeral run database"
    );
    let project = fixture.projected_checkout(&falkor);
    let _projection = Projection::new(&project, falkor);
    let mut router = fixture.router(true);
    let runtime = runtime();
    let (uri, status, mut payload) = recorded_case(REBUILD_OK);
    let uri = uri.replace(PROJECT, &project);
    payload["project_id"] = json!(project);
    assert_eq!(
        runtime.block_on(post(&mut router, &uri)),
        (status, payload),
        "{uri}"
    );

    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    conn.batch_execute(
        "UPDATE code_indexed_files SET graph_sync_attempted_at = NULL;
         ALTER TABLE code_indexed_files ADD CONSTRAINT fixture_reject_util_sync_attempt
         CHECK (file_path <> 'util.py' OR graph_sync_attempted_at IS NULL)",
    )
    .expect("make one file's rebuild attempt fail");
    assert_eq!(
        runtime.block_on(post(&mut router, &uri)),
        (
            StatusCode::BAD_REQUEST,
            json!({"detail": {"kind": "sync_failed", "message": "util.py: db error"}})
        ),
        "the route returns the CLI's structured error as detail",
    );
}

#[test]
fn clear_waits_for_the_existing_project_lock() {
    let Some(falkor) = isolated_falkor().expect("Falkor test guard") else {
        eprintln!("lifecycle lock checks require GOBBY_TEST_FALKOR_PASSWORD");
        return;
    };
    let fixture = Fixture::new();
    let project = fixture.projected_checkout(&falkor);
    let mut router = fixture.router(true);
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let mut lock = conn
        .transaction()
        .expect("hold the CLI lock in a transaction");
    // Match gcode's existing 64-bit project advisory lock key.
    lock.query_one(
        "SELECT pg_advisory_xact_lock(
           ('x' || substr(encode(sha256(convert_to('gcode:index:' || $1, 'UTF8')), 'hex'), 1, 16))::bit(64)::bigint
         )",
        &[&project],
    ).expect("acquire CLI project lock");

    let (uri, status, mut payload) = recorded_case(CLEAR_OK);
    let uri = uri.replace(PROJECT, &project);
    payload["project_id"] = json!(project);
    let clear = std::thread::spawn(move || runtime().block_on(post(&mut router, &uri)));
    let observed_lock_attempt = loop {
        if clear.is_finished() {
            break false;
        }
        // The CLI polls the advisory lock. Read its session's current or last statement.
        lock.batch_execute("SELECT pg_stat_clear_snapshot()")
            .expect("refresh activity");
        let attempted: bool = lock
            .query_one(
                "SELECT EXISTS (
                 SELECT FROM pg_stat_activity
                 WHERE datname = current_database() AND pid <> pg_backend_pid()
                   AND query LIKE 'SELECT pg_try_advisory_lock(%'
             )",
                &[],
            )
            .expect("observe the lock contender")
            .get(0);
        if attempted {
            break true;
        }
        std::thread::yield_now();
    };
    lock.rollback().expect("release CLI project lock");

    assert_eq!(clear.join().expect("clear worker"), (status, payload));
    assert!(
        observed_lock_attempt,
        "clear must attempt the CLI lock before mutating"
    );
}
