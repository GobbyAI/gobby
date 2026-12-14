use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_tasks::family::TasksFamily;
use serde_json::{Value, json};
use tower_service::Service;

#[test]
fn write_tools_join_the_production_tasks_registry() -> Result<()> {
    let pool = Arc::new(Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-tasks-write-dispatch-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let registry = production_registry(&mut ServeDeps {
        composer_release: None,
        pool,
        services: &mut Extensions::new(),
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })?;
    let present = registry
        .tools("gobby-tasks")
        .map(|tool| tool.name())
        .collect::<Vec<_>>();
    let missing = [
        "create_task",
        "delete_task",
        "add_dependency",
        "remove_dependency",
    ]
    .into_iter()
    .filter(|name| !present.contains(name))
    .collect::<Vec<_>>();
    assert!(
        missing.is_empty(),
        "missing native Tasks tools: {missing:?}"
    );
    Ok(())
}

const PROJECT: &str = "d4000000-0000-4000-8000-000000000001";
const BLOCKER: &str = "d4000000-0000-4000-8000-000000000002";
const CLOSED: &str = "d4000000-0000-4000-8000-000000000003";
const FENCE: &str = "tasks-http-write-test";

fn with_one_free_connection(test: impl AsyncFnOnce(Router, Arc<Pool>) -> Result<()>) -> Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-tasks-http-write-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?;
        let reserved = pool.get().await?;
        reserved
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'tasks-http-write');
                 INSERT INTO tasks (id, project_id, title, seq_num, path_cache)
                 VALUES ('{BLOCKER}', '{PROJECT}', 'blocker', 1, '1'),
                        ('{CLOSED}', '{PROJECT}', 'closed parent', 2, '2');
                 UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = '{CLOSED}';
                 INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{FENCE}', 1, 'fixture');"
            ))
            .await?;
        let pool = Arc::new(pool.with_fence(WriteFence::new(FENCE, 1)));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: Default::default(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::new(),
        });
        let family = TasksFamily::new();
        RouteFamily::<()>::start(&family, &context)
            .await
            .map_err(|error| anyhow::anyhow!("starting Tasks test family: {error:?}"))?;
        // Hold one checkout so the HTTP handlers share the only free connection.
        let result = test(family.router(), pool).await;
        drop(reserved);
        result
    });
    database.teardown()?;
    result
}

async fn http(
    router: &mut Router,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value)> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "tasks-http-write-user".into(),
            machine_id: "tasks-http-write-machine".into(),
            key_id: "tasks-http-write-key".into(),
        }))
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))?;
    http_response(router, request).await
}

async fn http_response(router: &mut Router, request: Request<Body>) -> Result<(StatusCode, Value)> {
    std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(router, cx)).await?;
    let response = router.call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    let value = serde_json::from_slice(&bytes)?;
    Ok((status, value))
}

#[test]
fn native_http_writes_complete_with_one_free_connection() -> Result<()> {
    with_one_free_connection(async |mut router, pool| {
        let (status, created) = http(
            &mut router,
            Method::POST,
            "/api/tasks",
            Some(json!({"title": "one connection", "project_id": PROJECT})),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let task_id = created["id"].as_str().expect("created task ID");
        let path = format!("/api/tasks/{task_id}");
        let (status, added) = http(
            &mut router,
            Method::POST,
            &format!("{path}/dependencies"),
            Some(json!({"depends_on": BLOCKER})),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{added}");
        assert_eq!(added["depends_on"], BLOCKER);

        let (status, removed) = http(
            &mut router,
            Method::DELETE,
            &format!("{path}/dependencies/{BLOCKER}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!(removed["removed"], true);

        let (status, deleted) = http(&mut router, Method::DELETE, &path, None).await?;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        let client = pool.get().await?;
        let remaining = client
            .query_opt(
                "SELECT id FROM tasks WHERE id = $1::text::uuid",
                &[&task_id],
            )
            .await?;
        assert!(remaining.is_none());
        Ok(())
    })
}

#[test]
fn native_http_create_refuses_missing_admission_closed_parent_and_priority_overflow() -> Result<()>
{
    with_one_free_connection(async |mut router, pool| {
        let unchecked = Request::post("/api/tasks")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"title": "unchecked create", "project_id": PROJECT}).to_string(),
            ))?;
        let (status, refused) = http_response(&mut router, unchecked).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{refused}");
        assert_eq!(
            refused,
            json!({"error": "Request rejected", "code": "admission_unavailable"})
        );

        let (status, closed) = http(
            &mut router,
            Method::POST,
            "/api/tasks",
            Some(json!({
                "title": "closed parent refusal", "project_id": PROJECT, "parent_task_id": CLOSED,
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{closed}");
        assert_eq!(
            closed,
            json!({"detail": "Parent task #2 is closed. Reopen it, or choose an open parent, before attaching work to it."})
        );
        let (status, overflow) = http(
            &mut router,
            Method::POST,
            "/api/tasks",
            Some(json!({
                "title": "priority overflow", "project_id": PROJECT, "priority": 2147483648_i64,
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{overflow}");
        assert_eq!(overflow, json!({"detail": "Internal server error"}));
        let client = pool.get().await?;
        let tasks: i64 = client
            .query_one("SELECT count(*) FROM tasks", &[])
            .await?
            .get(0);
        assert_eq!(tasks, 2, "refused requests must not write tasks");
        Ok(())
    })
}
