use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use gobby_core::{
    admission::{Admission as HttpAdmission, AgentClaims, Caller, Confinement, Refusal},
    family::FamilyContext,
    mcp::{ToolCaller, ToolContext, ToolError},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::{
    MemoryFamily,
    dream::{
        Admission, DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig,
        MemoryDreamService,
    },
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const ROOT: &str = "/memory/dream";
const PROJECT: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000bf26552);
const FORFEITED: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000cb26552);
const COMPLETED: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000cc26552);
const REVERT_FAILURE: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000ce26552);
const UNKNOWN: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000cd26552);
const FIXTURE: &str = r#"
INSERT INTO projects (id, name) VALUES
  ('29dd00aa-3014-4e59-8bbb-73000bf26552', 'dream route fixture');
INSERT INTO memories (id, project_id, content, created_at, updated_at, tags) VALUES
  ('29dd00aa-3014-4e59-8bbb-73000ca26552', '29dd00aa-3014-4e59-8bbb-73000bf26552',
   'dream route fixture memory', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', '[]');
INSERT INTO prompts (id, name, content, variables, scope, project_id) VALUES
  (gen_random_uuid(), 'memory/dream', '{% if candidates %}{{ candidates }}{% endif %}', '{}',
   'project', '29dd00aa-3014-4e59-8bbb-73000bf26552');
INSERT INTO memory_dream_runs (id, project_id, status, error) VALUES
  ('29dd00aa-3014-4e59-8bbb-73000cb26552', '29dd00aa-3014-4e59-8bbb-73000bf26552',
   'revert_forfeited', NULL),
  ('29dd00aa-3014-4e59-8bbb-73000cc26552', '29dd00aa-3014-4e59-8bbb-73000bf26552',
   'completed', NULL),
  ('29dd00aa-3014-4e59-8bbb-73000ce26552', '29dd00aa-3014-4e59-8bbb-73000bf26552',
   'completed', NULL);
INSERT INTO memory_dream_snapshots (run_id, memory_id, action, before_data, applied)
VALUES ('29dd00aa-3014-4e59-8bbb-73000ce26552', '29dd00aa-3014-4e59-8bbb-73000ca26552',
        'keep', '[]', TRUE);
"#;

struct Planner;

fn mcp_context(project: Option<Uuid>) -> ToolContext {
    ToolContext {
        project_id: project.map(|id| id.to_string()),
        caller: Some(ToolCaller::ApiKey {
            user_id: "fixture-user".into(),
        }),
        ..ToolContext::default()
    }
}

/// A family that has started, so its dream tools are open once a service is bound.
async fn started_family() -> MemoryFamily {
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &FamilyContext::unconfigured())
        .await
        .expect("start the memory family");
    family
}

#[tokio::test]
async fn mcp_dream_trigger_uses_bound_project() {
    let (_db, service) = setup().await;
    let admission = service
        .admit(&DreamRunRequest {
            project_id: Some(PROJECT),
            ..DreamRunRequest::default()
        })
        .await
        .expect("admit a scoped fixture run");
    let Admission::Admitted(run_id) = admission else {
        panic!("fresh database must admit the fixture run");
    };
    let family = started_family().await;
    assert!(family.bind_dream_http(service));
    let context = mcp_context(Some(PROJECT));
    let body = family
        .dispatch_dream_tool("memory_dream", &context, json!({}))
        .await
        .unwrap();
    assert_eq!(body["run_id"], json!(run_id));
    assert_eq!(body["coalesced"], true);
    assert_eq!(body["active"]["run_id"], json!(run_id));
    let forged = family
        .dispatch_dream_tool("memory_dream", &context, json!({"project_id": UNKNOWN}))
        .await;
    assert!(matches!(forged, Err(ToolError::InvalidArguments(_))));
    let unverified = family
        .dispatch_dream_tool("memory_dream", &ToolContext::default(), json!({}))
        .await;
    assert!(matches!(unverified, Err(ToolError::Failed { code, .. }) if code == "FORBIDDEN"));
    let conflict = family
        .dispatch_dream_tool("memory_dream", &context, json!({"dry_run": true}))
        .await
        .unwrap();
    assert_eq!(conflict["error_code"], "dream_run_conflict");
    assert_eq!(conflict["conflict"]["run_id"], json!(run_id));
}

#[tokio::test]
async fn mcp_dream_trigger_without_project_starts_an_aggregate() {
    let (_db, service) = setup().await;
    let family = started_family().await;
    assert!(family.bind_dream_http(Arc::clone(&service)));
    let body = family
        .dispatch_dream_tool("memory_dream", &mcp_context(None), json!({"dry_run": true}))
        .await
        .unwrap();
    assert_eq!(body["success"], true);
    assert_eq!(body["coalesced"], false);
    let run_id: Uuid = serde_json::from_value(body["run_id"].clone()).expect("return the run ID");
    let run = service
        .status(run_id)
        .await
        .unwrap()
        .expect("persist aggregate run");
    assert_eq!(run.project_id, None);
    assert_eq!(run.options["aggregate"], true);
    assert!(run.dry_run);
    service
        .shutdown()
        .await
        .expect("join background fixture work");
}

#[tokio::test]
async fn mcp_dream_status_matches_python() {
    let (_db, service) = setup().await;
    let family = started_family().await;
    assert!(family.bind_dream_http(service));
    let context = mcp_context(Some(PROJECT));
    let body = family
        .dispatch_dream_tool(
            "memory_dream_status",
            &context,
            json!({"run_id": COMPLETED}),
        )
        .await
        .unwrap();
    assert_eq!(body["success"], true);
    assert_eq!(body["run"]["id"], json!(COMPLETED));
    assert_eq!(body["run"]["status"], "completed");
    let created_at = body["run"]["created_at"].as_str().expect("creation time");
    assert!(created_at.ends_with("+00:00"), "{created_at}");
    assert!(body["run"].get("checkpoint").is_some());
    assert!(body["run"].get("summary").is_some());
    let missing = family
        .dispatch_dream_tool("memory_dream_status", &context, json!({"run_id": UNKNOWN}))
        .await
        .unwrap();
    assert_eq!(
        missing,
        json!({"success": false, "error": format!("Dream run not found: {UNKNOWN}")})
    );
}

#[tokio::test]
async fn mcp_dream_decisions_match_python() {
    let (_db, service) = setup().await;
    let family = started_family().await;
    assert!(family.bind_dream_http(service));
    let context = mcp_context(Some(PROJECT));
    let page = family
        .dispatch_dream_tool(
            "memory_dream_decisions",
            &context,
            json!({"run_id": REVERT_FAILURE}),
        )
        .await
        .unwrap();
    assert_eq!(page["run_id"], json!(REVERT_FAILURE));
    assert_eq!(page["decisions"], json!([]));
    assert_eq!(page["historical_rationale_missing"], true);
    assert_eq!(page["snapshots"][0]["action"], "keep");
    assert_eq!(page["next_offset"], Value::Null);
    let end = family
        .dispatch_dream_tool(
            "memory_dream_decisions",
            &context,
            json!({"run_id": REVERT_FAILURE, "offset": 1, "limit": 1}),
        )
        .await
        .unwrap();
    assert_eq!(end["snapshots"], json!([]));
    let invalid = family
        .dispatch_dream_tool(
            "memory_dream_decisions",
            &context,
            json!({"run_id": REVERT_FAILURE, "limit": 101}),
        )
        .await;
    assert!(matches!(invalid, Err(ToolError::InvalidArguments(_))));
}

#[tokio::test]
async fn mcp_dream_revert_matches_python() {
    let (_db, service) = setup().await;
    let family = started_family().await;
    assert!(family.bind_dream_http(service));
    let context = mcp_context(Some(PROJECT));
    let body = family
        .dispatch_dream_tool(
            "memory_dream_revert",
            &context,
            json!({"run_id": REVERT_FAILURE}),
        )
        .await
        .unwrap();
    assert_eq!(body["success"], false);
    assert_eq!(body["status"], "revert_failed");
    assert_eq!(body["error"], "Failed to revert 1 memory dream snapshot(s)");
    let body = family
        .dispatch_dream_tool(
            "memory_dream_revert",
            &context,
            json!({"run_id": COMPLETED}),
        )
        .await
        .unwrap();
    assert_eq!(body["success"], true);
    let body = family
        .dispatch_dream_tool(
            "memory_dream_revert",
            &context,
            json!({"run_id": COMPLETED}),
        )
        .await
        .unwrap();
    assert_eq!(
        body,
        json!({"success": true, "run_id": COMPLETED, "already_reverted": true})
    );
}

impl DreamPlanner for Planner {
    async fn generate(&self, _request: DreamPlannerRequest) -> Result<Value, String> {
        Ok(json!({"summary": "unused fixture", "actions": []}))
    }
}

async fn setup() -> (RunDatabase, Arc<MemoryDreamService<Planner>>) {
    let db = tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use isolated test hub");
        let identity = schema_identity();
        let db = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated database");
        connect_readwrite_without_grant(db.url())
            .expect("open private database")
            .batch_execute(FIXTURE)
            .expect("seed dream route fixture");
        db
    })
    .await
    .expect("prepare dream route database");
    let service = dream_service(&db, DreamServiceConfig::default());
    (db, service)
}

fn dream_service(db: &RunDatabase, config: DreamServiceConfig) -> Arc<MemoryDreamService<Planner>> {
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-memory-dream-routes-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build private pool");
    Arc::new(MemoryDreamService::new(Arc::new(pool), Planner, config))
}

async fn request(router: &Router, method: Method, path: &str, input: Value) -> (StatusCode, Value) {
    request_as(
        router,
        method,
        path,
        input,
        HttpAdmission::Admitted(Caller::BreakGlass),
    )
    .await
}

async fn request_as(
    router: &Router,
    method: Method,
    path: &str,
    input: Value,
    admission: HttpAdmission,
) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .extension(admission)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(input.to_string()))
                .expect("build HTTP request"),
        )
        .await
        .expect("serve HTTP request");
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("read HTTP response");
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).expect("decode HTTP response")
    };
    (status, body)
}

#[tokio::test]
async fn dream_trigger_matches_python() {
    let (_db, service) = setup().await;
    let admission = service
        .admit(&DreamRunRequest {
            project_id: Some(PROJECT),
            ..DreamRunRequest::default()
        })
        .await
        .expect("admit a scoped fixture run without executing it");
    let Admission::Admitted(run_id) = admission else {
        panic!("fresh database must admit the fixture run");
    };
    let router = MemoryFamily::dream_http_fixture(Some(service));
    let (status, body) = request(&router, Method::POST, ROOT, json!({"project_id": PROJECT})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["coalesced"], true);
    assert_eq!(body["run_id"], json!(run_id));
    assert_eq!(body["active"]["run_id"], json!(run_id));
    assert!(body["active"]["options"].get("_admitted_planner").is_none());
    let (status, body) = request(&router, Method::POST, ROOT, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error_code"], "dream_run_conflict");
    assert_eq!(body["conflict"]["run_id"], json!(run_id));
    assert!(
        body["conflict"]["options"]
            .get("_admitted_planner")
            .is_none()
    );
    let (status, body) = request(
        &router,
        Method::GET,
        &format!("{ROOT}/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["run"]["options"]["project_id"], json!(PROJECT));
    assert!(body["run"]["options"].get("_admitted_planner").is_none());
    let (status, _) = request(
        &router,
        Method::POST,
        ROOT,
        json!({"project_id": "invalid"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/memory_dream_dry_run_invalid.json"
    ))
    .expect("parse Python capture");
    let (status, body) = request(
        &router,
        Method::POST,
        ROOT,
        recording["request"]["body"].clone(),
    )
    .await;
    assert_eq!(json!(status.as_u16()), recording["response"]["status"]);
    assert_eq!(body, recording["response"]["body"]);
}

#[tokio::test]
async fn dream_fails_a_run_with_malformed_admitted_planner_settings() {
    let (database, service) = setup().await;
    let Admission::Admitted(id) = service
        .admit(&DreamRunRequest {
            project_id: Some(PROJECT),
            dry_run: true,
            ..DreamRunRequest::default()
        })
        .await
        .expect("admit a dream run")
    else {
        panic!("isolated run must be admitted");
    };
    let (database, before) = tokio::task::spawn_blocking(move || {
        let mut connection = connect_readwrite_without_grant(database.url())
            .expect("open private database");
        let rows = connection
            .execute(
                "UPDATE memory_dream_runs SET options = jsonb_set(options, '{_admitted_planner}', 'false')
                 WHERE id = $1",
                &[&id],
            )
            .expect("replace the saved planner pair with malformed data");
        assert_eq!(rows, 1);
        let runs: i64 = connection
            .query_one("SELECT count(*) FROM memory_dream_runs", &[])
            .expect("count seeded runs")
            .get(0);
        (database, runs)
    })
    .await
    .expect("corrupt the private fixture row");
    let run = service.execute_run(id).await.expect("finish the run");
    assert_eq!(run.status, "failed");
    assert_eq!(run.error.as_deref(), Some("dream storage request failed"));
    assert!(run.plan.is_none());

    let mut config = DreamServiceConfig::default();
    config.sweep.planner.candidates = vec![
        json!("endpoint:fixture-first/first-model"),
        json!({"candidate": "endpoint:fixture-second/second-model", "extra": "private fixture"}),
    ];
    let service = dream_service(&database, config);
    let router = MemoryFamily::dream_http_fixture(Some(Arc::clone(&service)));
    let (status, body) = request(&router, Method::POST, ROOT, json!({"project_id": PROJECT})).await;
    let reason = "memory.dream.candidates entry 2 is invalid";
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({"success": false, "error_code": "unavailable", "error": reason})
    );
    let error = service
        .run_nightly()
        .await
        .expect_err("refuse the nightly run");
    assert_eq!(error.to_string(), reason);
    let after: i64 = tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(database.url())
            .expect("open private database")
            .query_one("SELECT count(*) FROM memory_dream_runs", &[])
            .expect("count runs after both refusals")
            .get(0)
    })
    .await
    .expect("read refused admissions");
    assert_eq!(after, before);
}

#[tokio::test]
async fn dream_unscoped_trigger_starts_an_aggregate() {
    let (_db, service) = setup().await;
    let router = MemoryFamily::dream_http_fixture(Some(Arc::clone(&service)));
    let (status, body) = request(&router, Method::POST, ROOT, json!({"dry_run": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["success"], true);
    let run_id = serde_json::from_value(body["run_id"].clone()).expect("read admitted run ID");
    let row = service.status(run_id).await.unwrap().unwrap();
    assert_eq!(row.project_id, None);
    assert_eq!(row.options["aggregate"], true);
    assert!(row.dry_run);
    service.shutdown().await.expect("close fixture service");
}

#[tokio::test]
async fn dream_status_matches_python() {
    let (_db, service) = setup().await;
    let router = MemoryFamily::dream_http_fixture(Some(service));
    let (status, body) = request(
        &router,
        Method::GET,
        &format!("{ROOT}/{COMPLETED}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["run"]["id"], json!(COMPLETED));
    assert_eq!(body["run"]["project_id"], json!(PROJECT));
    assert_eq!(body["run"]["status"], "completed");
    assert_eq!(body["run"]["dry_run"], false);
    for field in ["created_at", "updated_at"] {
        let time = body["run"][field].as_str().expect("recorded time");
        assert!(time.ends_with('Z'), "{field}: {time}");
    }
    let (status, body) = request(
        &router,
        Method::GET,
        &format!("{ROOT}/{UNKNOWN}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], format!("Dream run not found: {UNKNOWN}"));
}

#[tokio::test]
async fn unsupported_dream_prompt_status_is_waived() {
    let (_db, service) = setup().await;
    let run = service
        .run(&DreamRunRequest {
            project_id: Some(PROJECT),
            dry_run: true,
            ..DreamRunRequest::default()
        })
        .await
        .expect("execute the run with the fixture prompt override");
    assert_eq!(run.error.as_deref(), Some("invalid dream prompt"));
    let router = MemoryFamily::dream_http_fixture(Some(Arc::clone(&service)));
    let (status, body) = request(
        &router,
        Method::GET,
        &format!("{ROOT}/{}", run.id),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["run"]["status"], "failed");
    assert_eq!(body["run"]["error"], "invalid dream prompt: memory/dream");

    let family = started_family().await;
    assert!(family.bind_dream_http(service));
    let body = family
        .dispatch_dream_tool(
            "memory_dream_status",
            &mcp_context(Some(PROJECT)),
            json!({"run_id": run.id}),
        )
        .await
        .expect("get refused prompt status via MCP");
    assert_eq!(body["run"]["status"], "failed");
    assert_eq!(body["run"]["error"], "invalid dream prompt: memory/dream");
}

#[tokio::test]
async fn dream_revert_status_is_waived() {
    let (_db, service) = setup().await;
    let router = MemoryFamily::dream_http_fixture(Some(service));
    let (status, body) = request(
        &router,
        Method::POST,
        &format!("{ROOT}/{REVERT_FAILURE}/revert"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["detail"],
        "Failed to revert 1 memory dream snapshot(s)"
    );
    let (status, body) = request(
        &router,
        Method::POST,
        &format!("{ROOT}/{FORFEITED}/revert"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["detail"],
        "Dream run cannot be reverted because its snapshots were forfeited"
    );
    let (status, body) = request(
        &router,
        Method::POST,
        &format!("{ROOT}/{COMPLETED}/revert"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    let (status, body) = request(
        &router,
        Method::POST,
        &format!("{ROOT}/{COMPLETED}/revert"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "run_id": COMPLETED, "already_reverted": true})
    );
    let (status, body) = request(
        &router,
        Method::POST,
        &format!("{ROOT}/{UNKNOWN}/revert"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], format!("Dream run not found: {UNKNOWN}"));
}

#[tokio::test]
async fn dream_missing_coordinator_returns_service_unavailable() {
    let router = MemoryFamily::dream_http_fixture::<Planner>(None);
    let (status, body) = request(&router, Method::POST, ROOT, json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"], "memory dream coordinator is unavailable");
}

#[tokio::test]
async fn dream_failed_launch_returns_internal_server_error() {
    let (_db, service) = setup().await;
    service
        .shutdown()
        .await
        .expect("stop the fixture coordinator");
    let router = MemoryFamily::dream_http_fixture(Some(service));
    let (status, body) = request(&router, Method::POST, ROOT, json!({})).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["success"], false);
    assert_eq!(body["status"], "failed");
}

#[tokio::test]
async fn dream_admission_refuses_agents_before_body_or_run_access() {
    let (db, service) = setup().await;
    let router = MemoryFamily::dream_http_fixture(Some(service));
    let agent = HttpAdmission::Admitted(Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: Uuid::new_v4().to_string(),
        project_id: PROJECT.to_string(),
        machine_id: Uuid::new_v4().to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }));
    let (status, body) = request_as(&router, Method::POST, ROOT, json!({}), agent.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "route_not_permitted");
    let (status, body) = request_as(
        &router,
        Method::POST,
        ROOT,
        json!({"project_id": "invalid"}),
        agent,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "route_not_permitted");
    let count: i64 = tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(db.url())
            .expect("open private run database")
            .query_one("SELECT count(*) FROM memory_dream_runs", &[])
            .expect("count the original seeded runs")
            .get(0)
    })
    .await
    .expect("read private run count");
    assert_eq!(count, 3);
}

#[tokio::test]
async fn dream_front_door_refusals_take_precedence() {
    let router = MemoryFamily::dream_http_fixture::<Planner>(None);
    let (status, body) = request_as(
        &router,
        Method::POST,
        ROOT,
        json!({"project_id": "invalid"}),
        HttpAdmission::Unauthenticated,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "missing_auth");
    let rejection = Refusal::new(StatusCode::FORBIDDEN, Some("fixture_refused"));
    let (status, body) = request_as(
        &router,
        Method::POST,
        ROOT,
        json!({}),
        HttpAdmission::Rejected(rejection),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "fixture_refused");
}

#[tokio::test]
async fn dream_confined_browser_can_read_status_but_cannot_trigger_or_revert() {
    use gobby_core::{
        family::{ConfigEpoch, ContextParts, Extensions, LeaseState, config_channel},
        recovery_step::{RecoveryProgress, RecoveryRegistry, RecoverySlot},
    };

    let (db, service) = setup().await;
    let foreign_project = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let global = Uuid::new_v4();
    let aggregate = Uuid::new_v4();
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut connection = connect_readwrite_without_grant(&url).expect("open private database");
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'other dream project')",
                &[&foreign_project],
            )
            .expect("seed the foreign project");
        connection
            .execute(
                "INSERT INTO memory_dream_runs (id, project_id, status, options) VALUES
                    ($1, $2, 'completed', '{}'),
                    ($3, NULL, 'completed', '{}'),
                    ($4, NULL, 'completed', '{\"aggregate\": true}')",
                &[&foreign, &foreign_project, &global, &aggregate],
            )
            .expect("seed status scope controls");
    })
    .await
    .expect("prepare status controls");

    let family = MemoryFamily::serve_records(true);
    assert!(family.bind_dream_http(service));
    let progress = RecoveryProgress::new();
    let mut extensions = Extensions::new();
    extensions.insert(RecoveryRegistry::default());
    extensions.insert(progress.clone());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let (_lease, lease) = tokio::sync::watch::channel(LeaseState::Active);
    let ctx = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: Some(lease),
        budget: None,
        serve_pool: None,
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    RouteFamily::<()>::start(&family, &ctx)
        .await
        .expect("start the served memory family");
    progress.succeed(0, RecoverySlot::MemoryProjectionRepair);
    progress.succeed(0, RecoverySlot::MemoryDreamReconcile);
    let router = RouteFamily::<()>::router(&family);
    let browser = HttpAdmission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: Uuid::new_v4().to_string(),
        project_id: PROJECT.to_string(),
        session_id: Some(Uuid::new_v4().to_string()),
        run_id: None,
        expires_at: i64::MAX,
    }));
    let (status, body) = request_as(
        &router,
        Method::GET,
        &format!("{ROOT}/{COMPLETED}"),
        Value::Null,
        browser.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["run"]["id"], json!(COMPLETED));
    for id in [COMPLETED, foreign, global, aggregate] {
        let path = format!("{ROOT}/{id}");
        let operator = request(&router, Method::GET, &path, Value::Null).await;
        assert_eq!(operator.0, StatusCode::OK);
        assert_eq!(operator.1["run"]["id"], json!(id));
    }
    for id in [COMPLETED, foreign, global, aggregate] {
        let path = format!("{ROOT}/{id}");
        let (status, body) =
            request_as(&router, Method::GET, &path, Value::Null, browser.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["run"]["id"], json!(id));
    }
    let (status, body) = request_as(
        &router,
        Method::GET,
        &format!("{ROOT}/{UNKNOWN}"),
        Value::Null,
        browser.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({"detail": format!("Dream run not found: {UNKNOWN}")})
    );
    let (status, _) = request_as(&router, Method::POST, ROOT, json!({}), browser.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request_as(
        &router,
        Method::POST,
        &format!("{ROOT}/{COMPLETED}/revert"),
        Value::Null,
        browser,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
