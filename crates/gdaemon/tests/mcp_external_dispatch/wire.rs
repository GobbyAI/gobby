use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::mcp::compat_client::CompatClient;
use gobby_daemon::mcp::proxy_backend::ProxyBackend;
use gobby_daemon::mcp::runtime;
use gobby_daemon::mcp::surface::{GatewayMount, GatewaySurface};

use super::*;

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

#[tokio::test]
async fn upstream_headers_stay_out_of_routed_rest_replies_and_logs() -> Result<()> {
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _logs = tracing::subscriber::set_default(subscriber);
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    world
        .server(SERVER, "http", Some(&format!("http://{address}/rpc")))
        .await?;
    world
        .server(
            "wire-auth-fixture",
            "http",
            Some(&format!("http://{address}/wire-auth")),
        )
        .await?;

    let auth = Arc::new(AuthState::new(
        "fixture-only".into(),
        None,
        Default::default(),
    )?);
    let mut state = FrontDoorState::new(address, BackendState::Down, auth);
    let client = CompatClient::new(InternalCaller::new(state.clone()), 1 << 20, 2);
    let registry = ToolRegistry::new(Vec::new())?;
    let table = BackendTable::compiled_default(&registry);
    let tools = NativeTools::new(registry, table, Arc::new(Unused))
        .with_proxy(Arc::new(ProxyBackend::new(world.policy.clone(), client)))
        .with_external(world.backend.clone());
    let (publisher, epoch) = config_channel(ConfigEpoch::unpublished());
    let context = |extensions| {
        FamilyContext::new(ContextParts {
            publisher: Arc::new(NoFrames),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(world.db.clone()),
            config: epoch.clone(),
            home: world.home.path().to_path_buf(),
            degraded: DegradedServices::default(),
            config_publisher: publisher.clone(),
            startup: None,
            extensions,
        })
    };
    let mut extensions = Extensions::new();
    extensions.insert(tools);
    let runtime = runtime::start(
        &context(extensions.clone()),
        "127.0.0.1",
        GatewayMount::Native,
        Arc::new(|| None),
    )
    .await;
    extensions.insert(runtime);
    state.context = Arc::new(context(extensions));

    for (name, tool) in [
        (SERVER, "wire_success"),
        ("wire-auth-fixture", "wire_error"),
    ] {
        let mut request = axum::http::Request::builder()
            .method(Method::POST)
            .uri(format!("/api/mcp/{name}/tools/{tool}"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))?;
        let caller = KeyIdentity {
            user_id: Uuid::from_u128(904).to_string(),
            machine_id: Uuid::from_u128(903).to_string(),
            key_id: "fixture-only".into(),
        };
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::ApiKey {
                user_id: caller.user_id.clone(),
                machine_id: caller.machine_id.clone(),
                key_id: caller.key_id.clone(),
            }));
        request
            .extensions_mut()
            .insert(VerifiedCredential::ApiKey(caller));
        let reply = GatewaySurface
            .serve_claim(&state, "127.0.0.1:45781".parse()?, request)
            .await
            .expect_err("the gateway owns the REST route");
        for (name, _) in WIRE_HEADERS {
            assert!(!reply.headers().contains_key(name));
        }
        let body = to_bytes(reply.into_body(), 1 << 20).await?;
        let body = std::str::from_utf8(&body)?;
        for marker in WIRE_MARKERS {
            assert!(!body.contains(marker));
        }
        if tool == "wire_success" {
            assert!(body.contains("wire-ok"));
        } else {
            assert!(body.contains("error"));
            assert!(!body.contains("synthetic private upstream response body"));
        }
    }
    assert_eq!(peer.calls.load(Ordering::Relaxed), 2);
    world.backend.shutdown().await;
    server.abort();
    let log = captured.0.lock().unwrap();
    for marker in WIRE_MARKERS {
        assert!(!String::from_utf8_lossy(&log).contains(marker));
    }
    Ok(())
}
