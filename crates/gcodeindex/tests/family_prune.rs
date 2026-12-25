#[path = "support/fixture.rs"]
mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use gobby_codeindex::jobs::prune::prune_step;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, LeaseState, config_channel,
};
use gobby_core::periodic::{NativeContext, NativeOutcome, NativeStep, NativeStop};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_runtime::active_credentials::ActiveCredentials;
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};
use support::{
    FOREIGN_PROJECT, Fixture, HUB, PROJECT, admitted_get, answer_request, family, runtime,
};
use tokio::sync::watch;

const PATH: &str = "/api/code-index/prune";
const OUTCOME: &str = include_str!("../../../tests/contracts/v3/code_index_prune_ok.json");
const INVALID_RETENTION: &str =
    include_str!("../../../tests/contracts/v3/code_index_prune_invalid_retention.json");
const QDRANT_KEY: &str = "databases.qdrant.api_key";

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
    publish_state(fixture, "active_values", key, value);
}

/// Sets `state[section][key]` in the fixture's published configuration row.
fn publish_state(fixture: &Fixture, section: &str, key: &str, value: Value) {
    let mut client =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let token = gobby_core::grant::deployment_token(fixture.home(true));
    assert_eq!(
        client
            .execute(
                "UPDATE config_active_state
                 SET state = jsonb_set(state, ARRAY[$1::text, $2::text], $3::text::jsonb)
                 WHERE deployment_token = $4",
                &[&section, &key, &value.to_string(), &token],
            )
            .expect("publish a prune setting"),
        1,
    );
}

fn fixture_pool(fixture: &Fixture) -> Arc<Pool> {
    fixture
        .context(fixture.home(true), Extensions::new())
        .serve_pool()
        .expect("fixture pool")
}

/// The prune routes with the credential resolver the daemon puts in its context.
fn router_with_credentials(fixture: &Fixture) -> Router {
    let home = fixture.home(true);
    let mut extensions = Extensions::new();
    extensions.insert(ActiveCredentials::new(fixture_pool(fixture), home));
    family()
        .router()
        .with_state(fixture.context(home, extensions))
}

/// Seals `value` as the daemon does when it publishes the binding of `key`.
async fn sealed(fixture: &Fixture, key: &str, value: &str) -> Value {
    let home = fixture.home(true);
    let token = gobby_core::grant::deployment_token(home);
    let sealed = SecretStore::new(fixture_pool(fixture), home.to_path_buf())
        .seal(
            value.as_bytes(),
            format!("config-binding:{token}:{key}:fp-1").as_bytes(),
        )
        .await
        .expect("seal a fixture credential");
    json!({"reference": "$secret:fixture_key", "fingerprint": "fp-1", "sealed": sealed})
}

/// Answers one Qdrant count request with no points and sends back the `api-key` it carried.
fn qdrant_key_observer() -> (String, mpsc::Receiver<Option<String>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("isolated Qdrant stub");
    let url = format!("http://{}", listener.local_addr().expect("stub address"));
    let (sender, observed) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("Qdrant request");
        let mut reader = BufReader::new(stream.try_clone().expect("request reader"));
        let (mut key, mut length) = (None, 0);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("request header");
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(": ") {
                match name.to_ascii_lowercase().as_str() {
                    "api-key" => key = Some(value.to_owned()),
                    "content-length" => length = value.parse().expect("content length"),
                    _ => {}
                }
            }
        }
        std::io::copy(&mut reader.take(length), &mut std::io::sink()).expect("request body");
        let body = json!({"result": {"count": 0}}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("answer the count request");
        let _ = sender.send(key);
    });
    (url, observed)
}

struct ScheduledFixture {
    fixture: Fixture,
    family: FamilyContext,
    fence: WriteFence,
    lease: watch::Sender<LeaseState>,
    stop: watch::Sender<bool>,
}

impl ScheduledFixture {
    fn new() -> Self {
        let fixture = Fixture::new();
        active_checkout(&fixture);
        publish_prune_config(&fixture, "code_index.content_retention_days", json!(2));
        let home = fixture.home(true);
        let token = gobby_core::grant::deployment_token(home);
        let fence = WriteFence::new(&token, 2);
        let mut client =
            connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
        client.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 2, 'fixture-secret')",
            &[&token],
        ).expect("fixture lease");
        client.execute(
            "INSERT INTO code_indexed_files
             (id, project_id, file_path, language, content_hash, graph_synced, vectors_synced, indexed_at, last_referenced_at)
             SELECT gen_random_uuid(), $1::text::uuid, name, 'python', name, false, false, now() - age, now() - age
             FROM (VALUES ('old', interval '3 days'), ('retained', interval '36 hours')) AS versions(name, age)",
            &[&PROJECT],
        ).expect("seed versions on both sides of the retention window");
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let (lease, receiver) = watch::channel(LeaseState::Active);
        let pool = Pool::build(
            fixture.database().url(),
            gobby_core::postgres_pool::PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-code-index-prune-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool")
        .with_fence(fence.clone());
        let family = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: Some(receiver),
            budget: None,
            serve_pool: Some(Arc::new(pool)),
            config,
            home: home.to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::new(),
        });
        Self {
            fixture,
            family,
            fence,
            lease,
            stop: watch::channel(false).0,
        }
    }

    fn step(&self) -> Arc<dyn NativeStep> {
        let native = ["code_index", "cron"].into_iter().collect();
        prune_step(&NativeContext {
            database_url: self.fixture.database().url(),
            home: self.fixture.home(true),
            fence: Some(&self.fence),
            family: Some(&self.family),
            native_families: Some(&native),
            clock: None,
        })
        .expect("construct unmounted prune step")
    }

    fn stop(&self) -> NativeStop {
        NativeStop(self.stop.subscribe())
    }
}

#[test]
fn native_prune_uses_published_retention_and_refuses_a_revoked_binding() {
    let scheduled = ScheduledFixture::new();
    let step = scheduled.step();
    let runtime = runtime();
    publish_prune_config(&scheduled.fixture, "code_index.enabled", json!(false));
    let disabled = runtime.block_on(step.run(scheduled.stop()));
    assert!(disabled.ok && disabled.count.is_none());
    assert_eq!(
        content_hashes(&scheduled.fixture, PROJECT),
        ["old", "retained"]
    );
    publish_prune_config(&scheduled.fixture, "code_index.enabled", json!(true));
    let active = runtime.block_on(step.run(scheduled.stop()));
    assert!(active.ok, "{active:?}");
    assert_eq!(active.count, Some(1));
    assert_eq!(active.next_delay, None);
    assert_eq!(content_hashes(&scheduled.fixture, PROJECT), ["retained"]);
    scheduled
        .family
        .serve_pool()
        .expect("fixture pool")
        .revoke_fence();
    assert!(!runtime.block_on(step.run(scheduled.stop())).ok);
}

#[test]
fn native_prune_refuses_a_stopped_or_lost_lease_before_work() {
    let scheduled = ScheduledFixture::new();
    let step = scheduled.step();
    let runtime = runtime();
    scheduled.stop.send_replace(true);
    assert!(!runtime.block_on(step.run(scheduled.stop())).ok);
    scheduled.stop.send_replace(false);
    scheduled.lease.send_replace(LeaseState::Lost);
    assert!(!runtime.block_on(step.run(scheduled.stop())).ok);
    assert_eq!(
        content_hashes(&scheduled.fixture, PROJECT),
        ["old", "retained"]
    );
}

#[test]
fn native_prune_has_one_flight_and_shares_the_operator_lock() {
    let scheduled = ScheduledFixture::new();
    let result = with_held_project_lock(&scheduled, |step| {
        runtime().block_on(async {
            let second = tokio::time::timeout(Duration::from_secs(1), step.run(scheduled.stop()))
                .await
                .expect("overlap skips immediately");
            assert!(second.ok && second.count.is_none());
            let other = scheduled.step().run(scheduled.stop()).await;
            assert!(other.ok && other.count.is_none());
        });
    });
    assert_eq!(result.count, Some(1));
    assert_eq!(content_hashes(&scheduled.fixture, PROJECT), ["retained"]);
}

#[test]
fn native_prune_joins_the_blocked_pass_on_shutdown() {
    let scheduled = ScheduledFixture::new();
    let result = with_held_project_lock(&scheduled, |_| {
        scheduled.stop.send_replace(true);
    });
    assert!(!result.ok);
    assert_eq!(
        content_hashes(&scheduled.fixture, PROJECT),
        ["old", "retained"]
    );
    scheduled.stop.send_replace(false);
    let retry = runtime().block_on(scheduled.step().run(scheduled.stop()));
    assert_eq!(retry.count, Some(1));
}

#[test]
fn native_prune_checks_lease_after_the_project_lock() {
    let scheduled = ScheduledFixture::new();
    let result = with_held_project_lock(&scheduled, |_| {
        scheduled.lease.send_replace(LeaseState::Lost);
    });
    assert!(!result.ok);
    assert_eq!(
        content_hashes(&scheduled.fixture, PROJECT),
        ["old", "retained"]
    );
}

fn with_held_project_lock(
    scheduled: &ScheduledFixture,
    on_lock: impl FnOnce(&dyn NativeStep),
) -> NativeOutcome {
    let step = scheduled.step();
    let mut client = connect_readwrite_without_grant(scheduled.fixture.database().url())
        .expect("fixture database");
    let mut lock = client.transaction().expect("lock transaction");
    lock.query_one(
        "SELECT pg_advisory_xact_lock(
           ('x' || substr(encode(sha256(convert_to('gcode:index:' || $1, 'UTF8')), 'hex'), 1, 16))::bit(64)::bigint
         )",
        &[&PROJECT],
    ).expect("hold project lock");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| runtime().block_on(step.run(scheduled.stop())));
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        loop {
            assert!(
                !first.is_finished(),
                "first step ended before the held lock"
            );
            lock.batch_execute("SELECT pg_stat_clear_snapshot()")
                .expect("refresh lock activity");
            let attempted: bool = lock
                .query_one(
                    "SELECT EXISTS (SELECT FROM pg_stat_activity
                  WHERE datname = current_database() AND pid <> pg_backend_pid()
                    AND query LIKE 'SELECT pg_try_advisory_lock(%')",
                    &[],
                )
                .expect("observe forced project lock")
                .get(0);
            if attempted {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "native prune did not reach the lock"
            );
            std::thread::yield_now();
        }
        on_lock(step.as_ref());
        lock.rollback().expect("release project lock");
        first.join().expect("first scheduled pass")
    })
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
fn prune_sends_the_stored_qdrant_key() {
    let fixture = Fixture::new();
    let runtime = runtime();
    let (url, observed) = qdrant_key_observer();
    publish_prune_config(&fixture, "databases.qdrant.url", json!(url));
    publish_prune_config(&fixture, QDRANT_KEY, json!("$secret:fixture_key"));
    let binding = runtime.block_on(sealed(&fixture, QDRANT_KEY, "stored-key"));
    publish_state(&fixture, "active_bindings", QDRANT_KEY, binding);

    let mut router = router_with_credentials(&fixture);
    assert_eq!(
        runtime.block_on(post(&mut router, "null")),
        recorded_response(OUTCOME),
    );
    assert_eq!(
        observed
            .recv_timeout(Duration::from_secs(10))
            .expect("one Qdrant count request"),
        Some("stored-key".to_owned()),
    );
}

#[test]
fn prune_refuses_unresolved_qdrant_key_before_connecting() {
    let fixture = Fixture::new();
    let runtime = runtime();
    let listener =
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("isolated Qdrant connection observer");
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
        QDRANT_KEY,
        json!("$secret:unresolved_fixture_key"),
    );
    let unavailable = (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "Code index pruner not available"}),
    );
    let assert_no_connection = |case: &str| {
        let error = listener
            .accept()
            .expect_err("prune must not connect without its configured key");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{case}");
    };

    let mut router = fixture.router(true);
    assert_eq!(runtime.block_on(post(&mut router, "null")), unavailable);
    assert_no_connection("no credential resolver");

    let unsealed = json!({
        "reference": "$secret:unresolved_fixture_key", "fingerprint": "fp-1", "sealed": null,
    });
    let foreign = runtime.block_on(sealed(&fixture, "databases.falkordb.password", "other"));
    for (case, binding) in [
        ("no binding", None),
        ("no sealed value", Some(unsealed)),
        ("a value sealed for another key", Some(foreign)),
    ] {
        if let Some(binding) = binding {
            publish_state(&fixture, "active_bindings", QDRANT_KEY, binding);
        }
        let mut router = router_with_credentials(&fixture);
        assert_eq!(
            runtime.block_on(post(&mut router, "null")),
            unavailable,
            "{case}"
        );
        assert_no_connection(case);
    }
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
