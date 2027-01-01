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
use gobby_core::hub_identity::{system_session_external_id, system_session_id};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureEvaluatorPort,
    ClosureSnapshot,
};
use gobby_tasks::family::{TasksActivation, TasksFamily};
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
const CLAIM_MACHINE: &str = "d4000000-0000-4000-8000-000000000004";
const CLAIM_SESSION: &str = "d4000000-0000-4000-8000-000000000005";
const FENCE: &str = "tasks-http-write-test";

/// Allows every closure, so the Tasks family's delete route has an evaluator bound.
struct Allowing;

impl ClosureEvaluator for Allowing {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        let task = snapshot.task["id"].as_str().unwrap_or_default();
        let decision = ClosureDecision {
            allowed: true,
            blockers: Vec::new(),
            policy_revision: "policy".into(),
            snapshot_revision: format!("revision-{task}"),
        };
        Box::pin(async move { Ok(decision) })
    }
}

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
        let mut extensions = Extensions::new();
        #[cfg(unix)]
        let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
        gobby_daemon::install_assignment_notifier(
            &mut extensions,
            &pool,
            Some(CLAIM_MACHINE),
            #[cfg(unix)]
            gobby_daemon::lifecycle::worker_ops::WorkerOps::new(worker_rx),
        );
        // The delete route refuses with 503 when no closure evaluator is bound.
        extensions.insert(ClosureEvaluatorPort(Arc::new(Allowing)));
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
            extensions,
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
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn seed_claim_recipient(pool: &Pool) -> Result<uuid::Uuid> {
    let machine = CLAIM_MACHINE.parse()?;
    let sender = system_session_id(machine);
    let sender_external_id = system_session_external_id(machine);
    pool.get()
        .await?
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'native-claim@example.test', 'Fixture owner', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{CLAIM_MACHINE}', id FROM owner;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{CLAIM_SESSION}', 'claim-recipient', '{CLAIM_MACHINE}', 'claude', '{PROJECT}', 1, 'idle'),
                    ('{sender}', '{sender_external_id}', '{CLAIM_MACHINE}', 'system', '{PROJECT}', 2, 'active');"
        ))
        .await?;
    Ok(sender)
}

async fn claim(router: &mut Router) -> Result<(StatusCode, Value)> {
    http(
        router,
        Method::POST,
        &format!("/api/tasks/{BLOCKER}/claim"),
        Some(json!({"session_id": "#1"})),
    )
    .await
}

/// Whether a Tasks family started over the installed notifier claims the claim route.
async fn claims_claim_route(machine_id: Option<&str>) -> Result<bool> {
    // The pool connects on first use. Neither the binding nor the route match uses it.
    let pool = Arc::new(Pool::build(
        "postgresql://127.0.0.1:1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-tasks-claim-binding-test".into(),
            acquire_timeout: Duration::from_millis(50),
        },
    )?);
    let mut extensions = Extensions::new();
    gobby_daemon::install_assignment_notifier(
        &mut extensions,
        &pool,
        machine_id,
        #[cfg(unix)]
        gobby_daemon::lifecycle::worker_ops::WorkerOps::new(tokio::sync::watch::channel(None).1),
    );
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: Default::default(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let family = TasksFamily::production(TasksActivation::Close);
    RouteFamily::<()>::start(&family, &context)
        .await
        .map_err(|error| anyhow::anyhow!("starting Tasks test family: {error:?}"))?;
    let (parts, ()) = Request::post(format!("/api/tasks/{BLOCKER}/claim"))
        .body(())?
        .into_parts();
    let claimed = RouteFamily::<()>::claims(&family, &parts);
    assert_eq!(
        RouteFamily::<()>::preflight_owned(&family, &parts.method, parts.uri.path()),
        claimed,
        "a claim and its preflight have one owner"
    );
    Ok(claimed)
}

#[tokio::test]
async fn installed_assignment_notifier_claims_the_claim_route() -> Result<()> {
    assert!(claims_claim_route(Some(CLAIM_MACHINE)).await?);
    Ok(())
}

#[tokio::test]
async fn claim_route_stays_proxied_without_a_uuid_machine_id() -> Result<()> {
    assert!(!claims_claim_route(None).await?);
    assert!(!claims_claim_route(Some("not-a-uuid")).await?);
    Ok(())
}

#[test]
fn native_http_claim_persists_assignment_notice() -> Result<()> {
    with_one_free_connection(async |mut router, pool| {
        let sender = seed_claim_recipient(&pool).await?;
        let (status, body) = claim(&mut router).await?;
        assert_eq!(status, StatusCode::OK, "native claim response: {body}");
        assert_eq!(body["state"]["owner_session_id"], CLAIM_SESSION);
        assert_eq!(body["warnings"], Value::Null);

        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT from_session, to_session::text, content, priority, message_type,
                        metadata_json::text FROM inter_session_messages",
                &[],
            )
            .await?;
        assert_eq!(row.get::<_, uuid::Uuid>(0), sender);
        assert_eq!(row.get::<_, String>(1), CLAIM_SESSION);
        assert_eq!(row.get::<_, String>(2), "#1 assigned: blocker");
        assert_eq!(row.get::<_, String>(3), "high");
        assert_eq!(row.get::<_, String>(4), "task_assignment");
        let metadata: Value = serde_json::from_str(&row.get::<_, String>(5))?;
        assert_eq!(
            metadata,
            json!({
                "task_id": BLOCKER, "task_ref": "#1", "task_title": "blocker",
                "task_status": "open", "assigned_session_id": CLAIM_SESSION, "wake_requested": true,
            })
        );
        Ok(())
    })
}

#[test]
fn native_http_claim_keeps_claim_when_assignment_notice_fails() -> Result<()> {
    with_one_free_connection(async |mut router, pool| {
        seed_claim_recipient(&pool).await?;
        {
            let mut client = pool.get().await?;
            let fixture = client.transaction().await?;
            // The login role installs fixture DDL. The request uses the restricted runtime role.
            fixture.batch_execute("SET LOCAL ROLE NONE").await?;
            fixture
                .batch_execute(
                    "CREATE FUNCTION synthetic_refuse_message() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN RAISE EXCEPTION 'synthetic notification refused'; END;
                     $$;
                     CREATE TRIGGER synthetic_refuse_message BEFORE INSERT ON inter_session_messages
                       FOR EACH ROW EXECUTE FUNCTION synthetic_refuse_message();",
                )
                .await?;
            fixture.commit().await?;
        }
        let (status, body) = claim(&mut router).await?;
        assert_eq!(status, StatusCode::OK, "native claim response: {body}");
        assert_eq!(body["warnings"][0]["source"], "assignment_notification");
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT claimed_by_session_id::text, (SELECT count(*) FROM inter_session_messages)
                   FROM tasks WHERE id = $1::text::uuid",
                &[&BLOCKER],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), CLAIM_SESSION);
        assert_eq!(row.get::<_, i64>(1), 0);
        Ok(())
    })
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

#[path = "tasks_write/closure_binding.rs"]
mod closure_binding;
