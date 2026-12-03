#[path = "support/fixture.rs"]
mod support;

use std::path::PathBuf;
use std::sync::Mutex;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use gobby_core::family::FamilyContext;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::RouteFamily;
use serde_json::{Value, json};
use support::{
    FOREIGN_PROJECT, Fixture, HUB, PROJECT, admitted_get, answer_request, family, runtime,
};

const PATH: &str = "/api/code-index/prune";
const OUTCOME: &str = include_str!("../../../tests/contracts/v3/code_index_prune_ok.json");
const INVALID_RETENTION: &str =
    include_str!("../../../tests/contracts/v3/code_index_prune_invalid_retention.json");

async fn post(router: &mut Router, body: impl Into<Body>) -> (StatusCode, Value) {
    let mut request = admitted_get(PATH);
    *request.method_mut() = Method::POST;
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    *request.body_mut() = body.into();
    answer_request(router, request).await
}

fn recorded_response(raw: &str) -> (StatusCode, Value) {
    let capture: Value = serde_json::from_str(raw).expect("recorded Python response");
    let status = capture["response"]["status"].as_u64().expect("status");
    (
        StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
            .expect("valid HTTP status"),
        capture["response"]["body"].clone(),
    )
}

fn active_checkout(fixture: &Fixture) -> PathBuf {
    let mut client =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let root = fixture.home(true).join("checkout");
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&root)
            .status()
            .expect("initialize fixture checkout history")
            .success()
    );
    std::fs::create_dir(root.join(".gobby")).expect("checkout metadata directory");
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "prune-fixture"}).to_string(),
    )
    .expect("checkout identity");
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'prune fixture')",
            &[&PROJECT],
        )
        .expect("register fixture checkout");
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&HUB, &PROJECT, &root.to_str().expect("UTF-8 fixture path")],
        )
        .expect("register checkout location");
    root
}

fn content_hashes(fixture: &Fixture, project: &str) -> Vec<String> {
    connect_readwrite_without_grant(fixture.database().url())
        .expect("fixture database")
        .query(
            "SELECT content_hash FROM code_indexed_files
             WHERE project_id = $1::text::uuid ORDER BY content_hash",
            &[&project],
        )
        .expect("read remaining content versions")
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

fn publish_prune_config(fixture: &Fixture, key: &str, value: Value) {
    let mut client =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let token = gobby_core::grant::deployment_token(fixture.home(true));
    assert_eq!(
        client
            .execute(
                "UPDATE config_active_state
                 SET state = jsonb_set(state, ARRAY['active_values', $1], $2::text::jsonb)
                 WHERE deployment_token = $3",
                &[&key, &value.to_string(), &token],
            )
            .expect("publish a prune setting"),
        1,
    );
}

#[test]
fn prune_route_returns_the_python_outcome() {
    let fixture = Fixture::new();
    let root = active_checkout(&fixture);
    publish_prune_config(&fixture, "code_index.content_retention_days", json!(2));
    let mut client =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    client
        .execute(
            "INSERT INTO code_indexed_files
                (id, project_id, file_path, language, content_hash, graph_synced,
                 vectors_synced, indexed_at, last_referenced_at)
             VALUES
                (gen_random_uuid(), $1::text::uuid, 'old.py', 'python', 'old', false, false,
                 now() - interval '3 days', now() - interval '3 days'),
                (gen_random_uuid(), $1::text::uuid, 'recent.py', 'python', 'recent', false, false,
                 now(), now()),
                (gen_random_uuid(), $1::text::uuid, 'retained.py', 'python', 'retained', false, false,
                 now() - interval '36 hours', now() - interval '36 hours'),
                (gen_random_uuid(), $1::text::uuid, 'src/pkg/main.py', 'python', 'referenced', true, true,
                 now() - interval '3 days', now() - interval '3 days'),
                (gen_random_uuid(), $2::text::uuid, 'foreign.py', 'python', 'foreign', false, false,
                 now() - interval '3 days', now() - interval '3 days')",
            &[&PROJECT, &FOREIGN_PROJECT],
        )
        .expect("seed content in both machines' checkouts");
    client
        .execute(
            "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
             VALUES ($1::text::uuid, $2::text::uuid, 'src/pkg/main.py', 'referenced')",
            &[&HUB, &PROJECT],
        )
        .expect("keep a referenced version");
    client
        .execute(
            "INSERT INTO code_index_prune_dirty_projects (machine_id, project_id, root_path, reason)
             VALUES ($1::text::uuid, $2::text::uuid, $3, 'fixture retry')",
            &[&HUB, &PROJECT, &root.to_str().expect("UTF-8 checkout path")],
        )
        .expect("seed active checkout retry");
    let mut router = fixture.router(true);
    let runtime = runtime();
    let outcome = recorded_response(OUTCOME);
    assert_eq!(
        runtime.block_on(post(&mut router, r#"{"force":true,"retention_days":5}"#)),
        outcome,
    );
    assert_eq!(
        content_hashes(&fixture, PROJECT),
        ["old", "recent", "referenced", "retained"]
    );
    assert!(
        client
            .query_opt(
                "SELECT reason FROM code_index_prune_dirty_projects
             WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
                &[&HUB, &PROJECT],
            )
            .expect("look up completed checkout retry")
            .is_none()
    );

    let overlay = tempfile::tempdir().expect("overlay checkout");
    let overlay_id = gobby_core::project::code_index_id_for_root(overlay.path());
    let missing_id: String = client
        .query_one("INSERT INTO projects (id, name) VALUES (gen_random_uuid(), 'missing root') RETURNING id::text", &[])
        .expect("register a missing checkout")
        .get(0);
    for (id, checkout) in [
        (&overlay_id, overlay.path().to_path_buf()),
        (&missing_id, root.join("absent")),
    ] {
        client
            .execute(
                "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid)",
                &[id],
            )
            .expect("seed indexed project");
        client
            .execute(
                "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&HUB, id, &checkout.to_str().expect("UTF-8 checkout path")],
            )
            .expect("seed selected checkout");
    }
    assert_eq!(
        runtime.block_on(post(&mut router, Body::empty())),
        (
            StatusCode::OK,
            json!({"completed": [PROJECT], "failed": [
                {"project_id": missing_id, "reason": format!("{missing_id}:failed")},
            ], "skipped": [{"project_id": overlay_id, "reason": "skipped_overlay"}]}),
        ),
    );
    assert_eq!(
        content_hashes(&fixture, PROJECT),
        ["recent", "referenced", "retained"]
    );
    assert_eq!(content_hashes(&fixture, FOREIGN_PROJECT), ["foreign"]);
    let reason: String = client
        .query_one(
            "SELECT reason FROM code_index_prune_dirty_projects
             WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
            &[&HUB, &missing_id],
        )
        .expect("read failed checkout retry")
        .get(0);
    assert_eq!(reason, "operator_prune_failed");
}

#[test]
fn prune_route_preserves_validation_and_failure_bodies() {
    let fixture = Fixture::new();
    let mut router = fixture.router(true);
    let runtime = runtime();
    let mut unconfigured = family().router().with_state(FamilyContext::unconfigured());
    let unavailable = (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "Code index pruner not available"}),
    );
    assert_eq!(
        runtime.block_on(post(&mut unconfigured, "null")),
        unavailable
    );
    assert_eq!(
        runtime.block_on(post(&mut unconfigured, r#"{"retention_days":0}"#)),
        recorded_response(INVALID_RETENTION),
    );
    for (body, detail) in [
        (
            "{",
            json!({"type": "json_invalid", "loc": ["body", 1], "msg": "JSON decode error",
                   "input": {}, "ctx": {"error": "Expecting property name enclosed in double quotes"}}),
        ),
        (
            r#"{"force":"maybe"}"#,
            json!({"type": "bool_parsing", "loc": ["body", "force"],
                   "msg": "Input should be a valid boolean, unable to interpret input", "input": "maybe"}),
        ),
        (
            r#"{"retention_days":"bad"}"#,
            json!({"type": "int_parsing", "loc": ["body", "retention_days"],
                   "msg": "Input should be a valid integer, unable to parse string as an integer", "input": "bad"}),
        ),
    ] {
        assert_eq!(
            runtime.block_on(post(&mut router, body)),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": [detail]})
            ),
            "request body {body:?}",
        );
    }
    publish_prune_config(&fixture, "code_index.enabled", json!(false));
    assert_eq!(runtime.block_on(post(&mut router, "null")), unavailable);
    publish_prune_config(&fixture, "code_index.enabled", json!(true));
    std::fs::write(
        fixture.home(true).join("bootstrap.yaml"),
        "database_url: postgresql://127.0.0.1:0/gobby_test\n",
    )
    .expect("make the fixture hub unreachable");
    assert_eq!(
        runtime.block_on(post(&mut router, "null")),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail": "Code index prune failed"}),
        ),
    );
}

#[test]
fn prune_refuses_unresolved_qdrant_key_before_connecting() {
    let fixture = Fixture::new();
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("isolated Qdrant connection observer");
    listener
        .set_nonblocking(true)
        .expect("nonblocking observer");
    let address = listener.local_addr().expect("observer address");
    publish_prune_config(
        &fixture,
        "databases.qdrant.url",
        json!(format!("http://{address}")),
    );
    publish_prune_config(
        &fixture,
        "databases.qdrant.api_key",
        json!("$secret:unresolved_fixture_key"),
    );

    let mut router = fixture.router(true);
    assert_eq!(
        runtime().block_on(post(&mut router, "null")),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Code index pruner not available"}),
        ),
    );
    let error = listener
        .accept()
        .expect_err("prune must not connect without its configured key");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    assert!(conn.query_opt(
        "SELECT 1 FROM code_indexed_project_states WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
        &[&HUB, &PROJECT],
    ).expect("read original selector").is_some());
}

#[test]
fn forced_prune_waits_under_existing_project_lock_policy() {
    let fixture = Fixture::new();
    active_checkout(&fixture);
    let mut client =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let mut lock = client.transaction().expect("lock transaction");
    lock.query_one(
        "SELECT pg_advisory_xact_lock(
           ('x' || substr(encode(sha256(convert_to('gcode:index:' || $1, 'UTF8')), 'hex'), 1, 16))::bit(64)::bigint
         )",
        &[&PROJECT],
    )
    .expect("hold the CLI project lock");

    let mut router = fixture.router(true);
    assert_eq!(
        runtime().block_on(post(&mut router, r#"{"force":false}"#)),
        (
            StatusCode::OK,
            json!({"completed": [], "failed": [], "skipped": [
                {"project_id": PROJECT, "reason": "skipped_locked"},
            ]}),
        ),
    );

    let forced =
        std::thread::spawn(move || runtime().block_on(post(&mut router, r#"{"force":true}"#)));
    let observed = loop {
        if forced.is_finished() {
            break false;
        }
        lock.batch_execute("SELECT pg_stat_clear_snapshot()")
            .expect("refresh lock activity");
        let attempted: bool = lock
            .query_one(
                "SELECT EXISTS (
                   SELECT FROM pg_stat_activity
                   WHERE datname = current_database() AND pid <> pg_backend_pid()
                     AND query LIKE 'SELECT pg_try_advisory_lock(%'
                 )",
                &[],
            )
            .expect("observe the forced project lock attempt")
            .get(0);
        if attempted {
            break true;
        }
        std::thread::yield_now();
    };
    lock.rollback().expect("release CLI project lock");
    assert_eq!(
        forced.join().expect("forced prune"),
        recorded_response(OUTCOME)
    );
    assert!(observed, "forced prune must wait on the held project lock");
}

struct MaintenanceLog(Mutex<Vec<Value>>);

impl log::Log for MaintenanceLog {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        if let Ok(event) = serde_json::from_str::<Value>(&record.args().to_string())
            && event["event"] == "targeted_prune"
        {
            self.0.lock().expect("maintenance log").push(event);
        }
    }

    fn flush(&self) {}
}

#[test]
fn prune_emits_targeted_maintenance_outcome() {
    static LOG: MaintenanceLog = MaintenanceLog(Mutex::new(Vec::new()));
    log::set_logger(&LOG).expect("capture native maintenance events");
    log::set_max_level(log::LevelFilter::Info);
    let fixture = Fixture::new();
    let root = active_checkout(&fixture);
    let mut router = fixture.router(true);
    assert_eq!(
        runtime().block_on(post(&mut router, r#"{"force":true}"#)),
        recorded_response(OUTCOME),
    );
    let events = LOG.0.lock().expect("maintenance log");
    let event = events
        .iter()
        .find(|event| event["root_path"] == root.to_str().expect("fixture path"))
        .expect("targeted event for this checkout");
    assert_eq!(event["project_id"], PROJECT);
    assert_eq!(event["outcome"], "completed");
    assert!(event["run_id"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(
        event["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
    );
    assert!(event.get("command").is_none());
    assert!(event.get("database_url").is_none());
}
