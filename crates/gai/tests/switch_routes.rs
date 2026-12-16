use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use gobby_ai::{
    AI_EMBEDDING_SWITCH,
    switch::coordinator::{EmbeddingSwitchCoordinator, SwitchRun, SwitchRunInput, SwitchRunner},
};
use gobby_core::{
    admission::{Admission, AgentClaims, Caller},
    family::{
        ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
        config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
    schema::SchemaRunner,
};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::{
    database::start_run_database,
    hub_guard::{DbUrlError, check_test_hub, database_url_for_tests},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower_service::Service;

struct NoBroadcast;

#[tokio::test]
async fn switch_mutations_refuse_agent_admission_before_reading_context() {
    let context = Arc::new(FamilyContext::unconfigured());
    let family: &dyn RouteFamily<Arc<FamilyContext>> = &AI_EMBEDDING_SWITCH;
    assert!(!family.claim_enabled(&context));
    let mut router: Router = family.router().with_state(context);
    let agent = Admission::Admitted(Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: "synthetic-session".into(),
        project_id: "synthetic-project".into(),
        machine_id: "synthetic-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 1,
    }));

    for (caller, expected) in [
        (agent, StatusCode::FORBIDDEN),
        (
            Admission::Admitted(Caller::BreakGlass),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        for operation in ["start", "resume", "abort"] {
            let request = Request::post(format!("/api/embeddings/switch/{operation}"))
                .extension(caller.clone())
                .body(Body::empty())
                .expect("build switch request");
            let response = router.call(request).await.expect("dispatch switch request");
            assert_eq!(response.status(), expected, "{operation}");
        }
    }
}

impl FramePublisher for NoBroadcast {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

struct StatusOnlyRunner;

impl SwitchRunner for StatusOnlyRunner {
    fn run(&self, _: SwitchRunInput) -> SwitchRun<'_> {
        panic!("reading switch status must not launch the runner")
    }
}

#[test]
fn switch_routes_match_python() {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return,
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("isolated test hub");
    let database = start_run_database(&guard).expect("isolated database for switch routes");
    let mut client =
        connect_readwrite_without_grant(database.url()).expect("connect to test database");
    SchemaRunner::new(&mut client, "public")
        .and_then(|runner| {
            runner
                .with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
                .apply()
        })
        .expect("apply the test schema");
    drop(client);

    let home = tempfile::tempdir().expect("isolated home");
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-test-ai-switch-routes".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )
        .expect("build switch route pool"),
    );
    let secrets = Arc::new(SecretStore::new(
        Arc::clone(&pool),
        home.path().to_path_buf(),
    ));
    let mut extensions = Extensions::new();
    extensions.insert(EmbeddingSwitchCoordinator::new(
        Arc::clone(&pool),
        secrets,
        Arc::new(StatusOnlyRunner),
    ));
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = Arc::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(NoBroadcast),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.path().to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }));

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build route test runtime")
        .block_on(async {
            let mut router: Router =
                RouteFamily::<Arc<FamilyContext>>::router(&AI_EMBEDDING_SWITCH).with_state(context);
            let response = router
                .call(
                    Request::get("/api/embeddings/switch/status")
                        .body(Body::empty())
                        .expect("build status request"),
                )
                .await
                .expect("dispatch switch status");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "configured switch status must reach the native route"
            );
            let body = response
                .into_body()
                .collect()
                .await
                .expect("collect status")
                .to_bytes();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).expect("decode status JSON"),
                json!({
                    "run_id": null,
                    "status": "not_found",
                    "message": "No embedding switch exists",
                })
            );
        });
}
