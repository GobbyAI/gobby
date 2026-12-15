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
        .and_then(|mut runner| runner.apply())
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
