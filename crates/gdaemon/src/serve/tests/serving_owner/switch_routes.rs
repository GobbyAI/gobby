use std::{collections::BTreeMap, path::Path, sync::Arc};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use gobby_ai::switch::coordinator::{
    EmbeddingSwitchCoordinator, SwitchRun, SwitchRunInput, SwitchRunner,
};
use gobby_core::{
    api_key_format,
    embedding_generation::EmbeddingServingSlot,
    family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, StartForm, config_channel},
    postgres_pool::Pool,
};
use gobby_runtime::secrets::SecretStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};

use super::{NativeConsumer, arm_fence, await_serving, with_hub};
use crate::{
    front_door::{
        FrontDoor, FrontDoorState,
        auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture},
        health::BackendState,
        proxy::client_for,
        registry::FAMILIES,
        routes::RouteTable,
    },
    lifecycle::worker_handshake::RunnerMode,
    periodic::{self, AdmissionDeps, Registry},
    serve::{
        embedding_generation::{ServingConsumer, ServingRegistration},
        install_mcp_runtime,
    },
};

async fn composed_context(pool: Arc<Pool>, home: &Path, extensions: Extensions) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let parts = ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    };
    let activation = [gobby_core::family::lifecycle::ActivationEntry {
        family: &gobby_memory::MEMORY,
        backend: gobby_core::bootstrap::RouteBackend::Native,
    }];
    FamilyContext::new(
        install_mcp_runtime(parts, &activation)
            .await
            .expect("memory runtime installation"),
    )
}

struct StatusOnlyRunner;

impl SwitchRunner for StatusOnlyRunner {
    fn run(&self, _: SwitchRunInput) -> SwitchRun<'_> {
        panic!("reading switch status must not launch the runner")
    }
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "fixture-user".into(),
                machine_id: "fixture-machine".into(),
                key_id: "fixture-key".into(),
            }))
        })
    }
}

#[test]
fn configured_switch_status_is_served_at_the_front_door() {
    with_hub(async |pool, _| {
        let home = tempfile::tempdir().expect("isolated home");
        let mut extensions = Extensions::new();
        extensions.insert(EmbeddingSwitchCoordinator::new(
            Arc::clone(&pool),
            Arc::new(SecretStore::new(
                Arc::clone(&pool),
                home.path().to_path_buf(),
            )),
            Arc::new(StatusOnlyRunner),
        ));
        let key = api_key_format::encode(&[7; 32]);
        let auth = AuthState::new(
            "switch-test-secret".into(),
            Some(Arc::new(FixtureKey(api_key_format::hash(&key)))),
            Default::default(),
        )
        .expect("fixture authorization");
        let mut state = FrontDoorState::new(
            "127.0.0.1:9".parse().unwrap(),
            BackendState::Down,
            Arc::new(auth),
        );
        state.client = client_for(StartForm::NoWorker);
        state.context = Arc::new(composed_context(pool, home.path(), extensions).await);
        let selected = BTreeMap::from([(
            "ai-embedding-switch".to_owned(),
            gobby_core::bootstrap::RouteBackend::Native,
        )]);
        let routes = RouteTable::new(FAMILIES, &selected, &state);
        let door = FrontDoor::new(state, routes);
        let request = Request::get("/api/embeddings/switch/status")
            .header("host", "127.0.0.1:60887")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        let response = door
            .handle(request, "127.0.0.1:4100".parse().unwrap(), false)
            .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "configured switch status must reach the native handler through the front door",
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"run_id": null, "status": "not_found", "message": "No embedding switch exists"}),
        );
    });
}

#[test]
fn switch_context_observes_the_native_consumer_serving_generation() {
    with_hub(async |pool, id| {
        let home = tempfile::tempdir().expect("isolated home");
        let fence = arm_fence(&pool, 1).await;
        let consumer = Arc::new(ServingConsumer::new(Arc::new(NativeConsumer)));
        let registration = ServingRegistration::new(Arc::clone(&pool), Arc::clone(&consumer), id);
        let registry = Arc::new(Registry::new(vec![ServingRegistration::group()]));
        let mut extensions = Extensions::new();
        extensions.insert_shared(Arc::clone(&consumer));
        let context = composed_context(pool, home.path(), extensions).await;

        registration.bind(&registry, &fence).unwrap();
        let driver = periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true })
            .expect("start the serving driver");
        let serving = await_serving(|| consumer.current()).await;
        let observed = context
            .extension::<EmbeddingServingSlot>()
            .and_then(|slot| slot.current());
        driver.lease_lost().await;

        let serving = serving.expect("the native consumer publishes a serving generation");
        let observed = observed.expect("the switch context sees the incumbent serving generation");
        assert!(Arc::ptr_eq(&serving, &observed));
    });
}
