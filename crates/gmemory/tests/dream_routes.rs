use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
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
const FAILED: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000ca26552);
const FORFEITED: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000cb26552);
const COMPLETED: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000cc26552);
const UNKNOWN: Uuid = Uuid::from_u128(0x29dd00aa_3014_4e59_8bbb_73000cd26552);
const FIXTURE: &str = r#"
INSERT INTO projects (id, name) VALUES
  ('29dd00aa-3014-4e59-8bbb-73000bf26552', 'dream route fixture');
INSERT INTO memory_dream_runs (id, project_id, status, error) VALUES
  ('29dd00aa-3014-4e59-8bbb-73000ca26552', '29dd00aa-3014-4e59-8bbb-73000bf26552',
   'failed', 'invalid dream prompt'),
  ('29dd00aa-3014-4e59-8bbb-73000cb26552', '29dd00aa-3014-4e59-8bbb-73000bf26552',
   'revert_forfeited', NULL),
  ('29dd00aa-3014-4e59-8bbb-73000cc26552', '29dd00aa-3014-4e59-8bbb-73000bf26552',
   'completed', NULL);
"#;

struct Planner;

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
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-memory-dream-routes-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build private pool");
    let service = MemoryDreamService::new(Arc::new(pool), Planner, DreamServiceConfig::default());
    (db, Arc::new(service))
}

async fn request(router: &Router, method: Method, path: &str, input: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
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
    let (status, body) = request(&router, Method::POST, ROOT, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error_code"], "dream_run_conflict");
    assert_eq!(body["conflict"]["run_id"], json!(run_id));
    let (status, _) = request(
        &router,
        Method::POST,
        ROOT,
        json!({"project_id": "invalid"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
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
    let router = MemoryFamily::dream_http_fixture(Some(Arc::clone(&service)));
    let (status, body) = request(
        &router,
        Method::GET,
        &format!("{ROOT}/{FAILED}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["run"]["status"], "failed");
    assert_eq!(body["run"]["error"], "invalid dream prompt: memory/dream");
    assert_eq!(
        service
            .status(FAILED)
            .await
            .unwrap()
            .unwrap()
            .error
            .as_deref(),
        Some("invalid dream prompt")
    );
}

#[tokio::test]
async fn dream_revert_status_is_waived() {
    let (_db, service) = setup().await;
    let router = MemoryFamily::dream_http_fixture(Some(service));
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
