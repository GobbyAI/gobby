#[path = "support/fixture.rs"]
mod support;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use serde_json::{Value, json};
use support::{
    FOREIGN, FOREIGN_PROJECT, Fixture, HUB, PROJECT, admitted_get, answer_request, family, runtime,
};

const PATH: &str = "/api/code-index/invalidate";
const INVALIDATE_OK: &str =
    include_str!("../../../tests/contracts/v3/code_index_invalidate_ok.json");
const MISSING_PROJECT: &str =
    include_str!("../../../tests/contracts/v3/code_index_invalidate_missing_project.json");

async fn post(router: &mut Router, body: impl Into<Body>) -> (StatusCode, Value) {
    post_with_type(router, body, "application/json").await
}

async fn post_with_type(
    router: &mut Router,
    body: impl Into<Body>,
    content_type: &'static str,
) -> (StatusCode, Value) {
    let mut request = admitted_get(PATH);
    *request.method_mut() = Method::POST;
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    *request.body_mut() = body.into();
    answer_request(router, request).await
}

fn recorded_response(record: &str) -> (StatusCode, Value) {
    let record: Value = serde_json::from_str(record).expect("recorded HTTP contract");
    let response = &record["response"];
    let status = response["status"].as_u64().expect("recorded status");
    (
        StatusCode::from_u16(u16::try_from(status).expect("HTTP status range"))
            .expect("recorded HTTP status"),
        response["body"].clone(),
    )
}

fn project_body(project: &str) -> String {
    json!({"project_id": project}).to_string()
}

fn add_selector(fixture: &Fixture, machine: &str, project: &str) {
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    conn.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, '/fixture/checkout')",
        &[&machine, &project],
    )
    .expect("add machine project selector");
}

fn seed_state(fixture: &Fixture, project: &str) {
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    conn.execute(
        "INSERT INTO code_indexed_files (id, project_id, file_path, language, content_hash)
         VALUES (gen_random_uuid(), $1::text::uuid, 'main.py', 'python', 'shared-main')",
        &[&project],
    )
    .expect("seed shared file facts");
    conn.execute(
        "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
         SELECT machine_id, project_id, 'main.py', 'shared-main' FROM code_indexed_project_states
         WHERE project_id = $1::text::uuid",
        &[&project],
    )
    .expect("select shared file for each machine");
    conn.execute(
        "INSERT INTO code_communities
            (machine_id, project_id, community_id, member_count, members, representatives,
             internal_edges, cohesion, boundary, member_signature, label_deterministic,
             label, label_source, label_candidates)
         SELECT machine_id, project_id, 1, 1, ARRAY['main'], ARRAY['main'], 0, 0,
                '[]'::jsonb, '0123456789abcdef', 'Main', 'Main', 'deterministic', ARRAY[]::text[]
         FROM code_indexed_project_states WHERE project_id = $1::text::uuid",
        &[&project],
    )
    .expect("seed each machine's community");
}

fn state_counts(fixture: &Fixture, machine: &str, project: &str) -> [i64; 4] {
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let row = conn
        .query_one(
            "SELECT
             (SELECT count(*) FROM code_indexed_project_states WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid),
             (SELECT count(*) FROM code_indexed_file_states WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid),
             (SELECT count(*) FROM code_communities WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid),
             (SELECT count(*) FROM code_indexed_files WHERE project_id = $2::text::uuid)",
            &[&machine, &project],
        )
        .expect("read selectors, communities and shared versions");
    [row.get(0), row.get(1), row.get(2), row.get(3)]
}

#[test]
fn invalidate_returns_python_bodies_for_indexed_and_unindexed_projects() {
    let fixture = Fixture::new();
    add_selector(&fixture, FOREIGN, PROJECT);
    seed_state(&fixture, PROJECT);
    seed_state(&fixture, FOREIGN_PROJECT);
    assert_eq!(state_counts(&fixture, HUB, PROJECT), [1, 1, 1, 1]);
    assert_eq!(state_counts(&fixture, FOREIGN, PROJECT), [1, 1, 1, 1]);
    assert_eq!(
        state_counts(&fixture, FOREIGN, FOREIGN_PROJECT),
        [1, 1, 1, 1]
    );

    let runtime = runtime();
    let mut router = fixture.router(false);
    let indexed = runtime.block_on(post(&mut router, project_body(PROJECT)));
    let foreign_only = runtime.block_on(post(&mut router, project_body(FOREIGN_PROJECT)));
    assert_eq!(indexed, recorded_response(INVALIDATE_OK));
    assert_eq!(
        foreign_only,
        (
            StatusCode::OK,
            json!({"status": "ok", "project_id": FOREIGN_PROJECT, "note": "not indexed"}),
        ),
    );
    assert_eq!(state_counts(&fixture, HUB, PROJECT), [0, 0, 0, 1]);
    assert_eq!(state_counts(&fixture, FOREIGN, PROJECT), [1, 1, 1, 1]);
    assert_eq!(
        state_counts(&fixture, FOREIGN, FOREIGN_PROJECT),
        [1, 1, 1, 1]
    );
}

#[test]
fn invalidate_overlay_keeps_pins_and_gaps() {
    let fixture = Fixture::new();
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let overlay = FOREIGN_PROJECT;
    add_selector(&fixture, HUB, overlay);
    seed_state(&fixture, PROJECT);
    seed_state(&fixture, overlay);
    conn.execute(
        "INSERT INTO code_overlay_pins
            (machine_id, overlay_project_id, file_path, source_project_id, content_hash, graph_projected)
         VALUES ($1::text::uuid, $2::text::uuid, 'main.py', $3::text::uuid, 'shared-main', true)",
        &[&HUB, &overlay, &PROJECT],
    )
    .expect("seed the overlay's parent pin");
    conn.execute(
        "INSERT INTO code_overlay_pin_gaps (machine_id, overlay_project_id, file_path)
         VALUES ($1::text::uuid, $2::text::uuid, 'gap.py')",
        &[&HUB, &overlay],
    )
    .expect("seed the overlay's tracked gap");

    let mut router = fixture.router(false);
    let (status, mut body) = recorded_response(INVALIDATE_OK);
    body["project_id"] = json!(overlay);
    assert_eq!(
        runtime().block_on(post(&mut router, project_body(overlay))),
        (status, body),
    );
    assert_eq!(state_counts(&fixture, HUB, overlay), [0, 0, 0, 1]);
    assert_eq!(state_counts(&fixture, HUB, PROJECT), [1, 1, 1, 1]);
    let pin = conn
        .query_one(
            "SELECT file_path, source_project_id::text, content_hash, graph_projected
             FROM code_overlay_pins WHERE machine_id = $1::text::uuid AND overlay_project_id = $2::text::uuid",
            &[&HUB, &overlay],
        )
        .expect("overlay pin survives invalidation");
    assert_eq!(pin.get::<_, String>(0), "main.py");
    assert_eq!(pin.get::<_, String>(1), PROJECT);
    assert_eq!(pin.get::<_, String>(2), "shared-main");
    assert!(pin.get::<_, bool>(3));
    let gap = conn
        .query_one(
            "SELECT file_path FROM code_overlay_pin_gaps
             WHERE machine_id = $1::text::uuid AND overlay_project_id = $2::text::uuid",
            &[&HUB, &overlay],
        )
        .expect("overlay gap survives invalidation");
    assert_eq!(gap.get::<_, String>(0), "gap.py");
}

#[test]
fn invalidate_refuses_without_deleting_on_contention() {
    let fixture = Fixture::new();
    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    seed_state(&fixture, PROJECT);
    let mut lock = conn.transaction().expect("lock transaction");
    lock.query_one(
        "SELECT pg_advisory_xact_lock(
           ('x' || substr(encode(sha256(convert_to('gcode:index:' || $1, 'UTF8')), 'hex'), 1, 16))::bit(64)::bigint
         )",
        &[&PROJECT],
    )
    .expect("hold the CLI project lock");

    let mut router = fixture.router(false);
    let response = runtime().block_on(post(&mut router, project_body(PROJECT)));
    lock.rollback().expect("release project lock");
    assert_eq!(
        response,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"status": "error", "message": "Internal server error", "error_logged": true}),
        ),
    );
    assert_eq!(state_counts(&fixture, HUB, PROJECT), [1, 1, 1, 1]);
}

#[test]
fn invalidate_follows_python_gates_and_errors() {
    let fixture = Fixture::new();
    let mut enabled = fixture.router(false);
    let mut unavailable = family().router().with_state(FamilyContext::unconfigured());
    let runtime = runtime();
    assert_eq!(
        runtime.block_on(post(&mut unavailable, project_body(PROJECT))),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "Code indexer not available"}),
        ),
    );
    assert_eq!(
        runtime.block_on(post(&mut enabled, "{}")),
        recorded_response(MISSING_PROJECT),
    );
    let invalid_bodies = [
        (
            "",
            json!({"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}),
        ),
        (
            "{",
            json!({"type": "json_invalid", "loc": ["body", 1], "msg": "JSON decode error", "input": {},
                    "ctx": {"error": "Expecting property name enclosed in double quotes"}}),
        ),
        (
            "{\"project_id\":42}",
            json!({"type": "string_type", "loc": ["body", "project_id"],
                                     "msg": "Input should be a valid string", "input": 42}),
        ),
        (
            "{\"project_id\":\"x\",}",
            json!({"type": "json_invalid", "loc": ["body", 17], "msg": "JSON decode error", "input": {},
                    "ctx": {"error": "Illegal trailing comma before end of object"}}),
        ),
    ];
    for (body, detail) in invalid_bodies {
        assert_eq!(
            runtime.block_on(post(&mut enabled, body)),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": [detail]})
            ),
            "invalid request {body:?}",
        );
    }
    let plain_text = project_body(PROJECT);
    assert_eq!(
        runtime.block_on(post_with_type(
            &mut enabled,
            plain_text.clone(),
            "text/plain"
        )),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": [{
                "type": "model_attributes_type", "loc": ["body"],
                "msg": "Input should be a valid dictionary or object to extract fields from",
                "input": plain_text,
            }]})
        ),
    );
    assert_eq!(
        runtime.block_on(post(&mut enabled, project_body(""))),
        (
            StatusCode::BAD_REQUEST,
            json!({"detail": "project_id is required"})
        ),
    );

    std::fs::write(
        fixture.home(true).join("bootstrap.yaml"),
        "database_url: postgresql://127.0.0.1:0/gobby_test\n",
    )
    .expect("point the fixture at an unreachable socket");
    let mut unreachable = fixture.router(true);
    assert_eq!(
        runtime.block_on(post(&mut unreachable, project_body(PROJECT))),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "Hub temporarily unavailable"}),
        ),
    );
    assert_eq!(
        runtime.block_on(post(&mut unreachable, "{}")),
        recorded_response(MISSING_PROJECT),
    );

    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    let token = gobby_core::grant::deployment_token(fixture.home(false));
    assert_eq!(
        conn.execute(
            "UPDATE config_active_state
             SET state = jsonb_set(state, '{active_values,code_index.enabled}', 'false')
             WHERE deployment_token = $1",
            &[&token],
        )
        .expect("disable the fixture indexer"),
        1,
    );
    let mut disabled = fixture.router(false);
    assert_eq!(
        runtime.block_on(post(&mut disabled, "{}")),
        recorded_response(MISSING_PROJECT),
    );
    assert_eq!(
        runtime.block_on(post(&mut disabled, "")),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": [{
                "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
            }]}),
        ),
    );
    assert_eq!(
        runtime.block_on(post(&mut disabled, project_body(""))),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "Code indexer not available"}),
        ),
    );
}

/// Takes the fence from a serve pool, given the deployment token.
type LoseFence = fn(&Pool, &str);

#[test]
fn invalidate_deletes_nothing_once_the_write_fence_is_lost() {
    let fixture = Fixture::new();
    seed_state(&fixture, PROJECT);
    let token = gobby_core::grant::deployment_token(fixture.home(false));
    let runtime = runtime();
    let lost: [(&str, LoseFence); 2] = [
        ("a revoked fence", |pool, _| pool.revoke_fence()),
        ("an epoch with no lease row", |pool, token| {
            pool.rebind_fence(WriteFence::new(token, 1));
        }),
    ];
    for (case, lose) in lost {
        let context = fixture.context(fixture.home(false), Extensions::new());
        lose(&context.serve_pool().expect("fixture serve pool"), &token);
        let mut router = family().router().with_state(context);
        assert_eq!(
            runtime.block_on(post(&mut router, project_body(PROJECT))),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"status": "error", "message": "Internal server error", "error_logged": true}),
            ),
            "{case}",
        );
        assert_eq!(state_counts(&fixture, HUB, PROJECT), [1, 1, 1, 1], "{case}");
    }

    let mut conn =
        connect_readwrite_without_grant(fixture.database().url()).expect("fixture database");
    conn.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture-secret')",
        &[&token],
    )
    .expect("seed the lease row at the fence's epoch");
    let context = fixture.context(fixture.home(false), Extensions::new());
    context
        .serve_pool()
        .expect("fixture serve pool")
        .rebind_fence(WriteFence::new(&token, 1));
    let mut router = family().router().with_state(context);
    assert_eq!(
        runtime.block_on(post(&mut router, project_body(PROJECT))),
        recorded_response(INVALIDATE_OK),
    );
    assert_eq!(state_counts(&fixture, HUB, PROJECT), [0, 0, 0, 1]);
}
