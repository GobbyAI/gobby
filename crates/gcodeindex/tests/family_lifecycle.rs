mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use gobby_code::node::hub::job_maintenance::ProjectionTargets;
use gobby_codeindex::jobs::child::redact;
use gobby_codeindex::jobs::native::{maintenance_step, projection_clear, sync_step};
use gobby_core::config::{FalkorConfig, QdrantConfig};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::periodic::{NativeContext, NativeOutcome, NativeStep, NativeStop};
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

/// An indexed project no machine selects and no registry row owns.
const ORPHAN: &str = "e2a5c4b6-8f7d-4c9e-9a0b-5d6c7b8a9f0e";

/// Sets one active value of the fixture's published configuration.
fn publish(fixture: &Fixture, key: &str, value: &Value) {
    let updated = connect_readwrite_without_grant(fixture.database().url())
        .expect("fixture database")
        .execute(
            "UPDATE config_active_state
             SET state = jsonb_set(state, ARRAY['active_values', $1::text], $2::text::jsonb)
             WHERE deployment_token = $3",
            &[
                &key,
                &value.to_string(),
                &gobby_core::grant::deployment_token(fixture.home(true)),
            ],
        )
        .expect("publish a setting");
    assert_eq!(updated, 1, "{key}");
}

/// A step `build` makes from a lease on the fixture's hub.
fn built(
    fixture: &Fixture,
    family: &FamilyContext,
    build: fn(&NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>>,
) -> Arc<dyn NativeStep> {
    let token = gobby_core::grant::deployment_token(fixture.home(true));
    let fence = gobby_core::write_fence::WriteFence::new(&token, 1);
    connect_readwrite_without_grant(fixture.database().url())
        .expect("fixture database")
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture-secret') ON CONFLICT (deployment_token) DO NOTHING",
            &[&token],
        )
        .expect("seed lease");
    family
        .serve_pool()
        .expect("fixture pool")
        .rebind_fence(fence.clone());
    build(&NativeContext {
        database_url: fixture.database().url(),
        home: fixture.home(true),
        fence: Some(&fence),
        family: Some(family),
        native_families: None,
        clock: None,
    })
    .expect("a lease with a family context builds the step")
}

fn attempt(runtime: &tokio::runtime::Runtime, step: &Arc<dyn NativeStep>) -> NativeOutcome {
    let (_sender, stop) = tokio::sync::watch::channel(false);
    runtime.block_on(step.run(NativeStop(stop)))
}

/// The built maintenance step issues through the production grant issuer and records in the
/// configured log file. The fixture deployment has no signing key, so the issuer refuses the
/// orphan's grant: no `gcode` child runs, and the refusal is the record.
#[test]
fn maintenance_step_issues_grants_and_logs_to_the_configured_file() {
    let fixture = Fixture::new();
    connect_readwrite_without_grant(fixture.database().url())
        .expect("fixture database")
        .execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid)",
            &[&ORPHAN],
        )
        .expect("seed an orphan");
    let log_file = fixture.home(true).join("logs").join("maintenance.log");
    publish(
        &fixture,
        "code_index.maintenance_log_file",
        &json!(log_file),
    );
    publish(
        &fixture,
        "code_index.maintenance_interval_seconds",
        &json!(1234),
    );
    publish(&fixture, "code_index.enabled", &json!(false));
    let family = fixture.context(fixture.home(true), Extensions::new());
    let step = built(&fixture, &family, maintenance_step);
    let runtime = runtime();
    let interval = Some(Duration::from_secs(1234));

    let disabled = attempt(&runtime, &step);
    assert!(disabled.ok, "{disabled:?}");
    assert_eq!(disabled.next_delay, interval);
    assert!(!log_file.exists(), "a disabled index runs no pass");

    publish(&fixture, "code_index.enabled", &json!(true));
    let ran = attempt(&runtime, &step);
    assert!(ran.ok, "{ran:?}");
    assert_eq!(ran.next_delay, interval);
    let record = std::fs::read_to_string(&log_file)
        .expect("the configured maintenance log")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("one JSON record a line"))
        .find(|record| record["project_id"] == ORPHAN)
        .expect("the orphan's record");
    assert_eq!(record["event"], "orphan_projection_cleanup");
    assert_eq!(record["exception_type"], "LaunchRefused");
    assert_eq!(
        record["exception_message"],
        format!("maintenance grant issue failed for project {ORPHAN}")
    );
}

/// Each sync pass asks for the interval published when it ran.
#[test]
fn sync_step_reports_the_configured_interval() {
    let fixture = Fixture::new();
    let family = fixture.context(fixture.home(true), Extensions::new());
    let step = built(&fixture, &family, sync_step);
    let runtime = runtime();
    for seconds in [0.25, 7.5] {
        publish(
            &fixture,
            "code_index.sync_worker_interval_seconds",
            &json!(seconds),
        );
        let outcome = attempt(&runtime, &step);
        assert_eq!(
            outcome,
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: Some(Duration::from_secs_f64(seconds)),
                count: Some(0),
            }
        );
    }
}

/// The periodic driver drops an idle step on a runtime thread when its lease ends. The sync
/// worker keeps its hub connection between passes, and a synchronous client panics when it
/// drops there.
#[test]
fn a_sync_step_that_ran_drops_inside_the_runtime() {
    let fixture = Fixture::new();
    let family = fixture.context(fixture.home(true), Extensions::new());
    let step = built(&fixture, &family, sync_step);
    let runtime = runtime();
    let ran = attempt(&runtime, &step);
    assert!(ran.ok, "the pass reached the hub: {ran:?}");

    runtime.block_on(async move { drop(step) });
}

/// A clear that reaches the hub and fails at the graph store names neither store's credential.
#[test]
fn failed_projection_clear_names_no_store_credential() {
    let fixture = Fixture::new();
    let clear = projection_clear(
        fixture.database().url().to_owned(),
        ProjectionTargets {
            machine_id: support::HUB.to_owned(),
            falkor: Some(FalkorConfig {
                host: "127.0.0.1".to_owned(),
                port: 1,
                password: Some("falkor-pass-6628".to_owned()),
            }),
            qdrant: Some(QdrantConfig {
                url: Some("http://127.0.0.1:1".to_owned()),
                api_key: Some("qdrant-key-6628".to_owned()),
            }),
        },
    );

    let error = redact(&clear(PROJECT).expect_err("an unreachable graph store fails the clear"));

    assert!(!error.is_empty());
    for secret in ["falkor-pass-6628", "qdrant-key-6628"] {
        assert!(!error.contains(secret), "{error}");
    }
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
