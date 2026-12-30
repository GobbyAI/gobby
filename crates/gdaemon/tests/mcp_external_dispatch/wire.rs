use std::net::SocketAddr;

use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::mcp::caller_sessions::HubCallerSessions;
use gobby_daemon::mcp::compat_client::CompatClient;
use gobby_daemon::mcp::proxy_backend::ProxyBackend;
use gobby_daemon::mcp::rest::CALL_PATH;
use gobby_daemon::mcp::runtime;
use gobby_daemon::mcp::surface::{GatewayMount, GatewaySurface};

use super::*;

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

async fn start_peer() -> Result<(
    Arc<Peer>,
    SocketAddr,
    tokio::task::JoinHandle<std::io::Result<()>>,
)> {
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((peer, address, server))
}

async fn gateway(world: &World, address: SocketAddr) -> Result<FrontDoorState> {
    gateway_with_sessions(world, address, Arc::new(Unused)).await
}

async fn gateway_with_sessions(
    world: &World,
    address: SocketAddr,
    sessions: Arc<dyn CallerSessions>,
) -> Result<FrontDoorState> {
    let auth = Arc::new(AuthState::new(
        "fixture-only".into(),
        None,
        Default::default(),
    )?);
    let mut state = FrontDoorState::new(address, BackendState::Down, auth);
    let client = CompatClient::new(InternalCaller::new(state.clone()), 1 << 20, 2);
    let registry = ToolRegistry::new(Vec::new())?;
    let table = BackendTable::compiled_default(&registry);
    let tools = NativeTools::new(registry, table, sessions)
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
    Ok(state)
}

async fn serve(state: &FrontDoorState, path: &str, body: &Value) -> Result<Response<Body>> {
    serve_with_project(state, path, body, None).await
}

async fn serve_with_project(
    state: &FrontDoorState,
    path: &str,
    body: &Value,
    project: Option<Uuid>,
) -> Result<Response<Body>> {
    let mut builder = axum::http::Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(project) = project {
        builder = builder.header("x-gobby-project-id", project.to_string());
    }
    let mut request = builder.body(Body::from(body.to_string()))?;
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
    Ok(GatewaySurface
        .serve_claim(state, "127.0.0.1:45781".parse()?, request)
        .await
        .expect_err("the gateway owns the REST route"))
}

#[tokio::test]
async fn upstream_headers_stay_out_of_routed_rest_replies_and_logs() -> Result<()> {
    let (captured, _logs) = capture_daemon_log();
    let world = World::new().await?;
    let (peer, address, server) = start_peer().await?;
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
    let state = gateway(&world, address).await?;

    for (name, tool) in [
        (SERVER, "wire_success"),
        ("wire-auth-fixture", "wire_error"),
    ] {
        let reply = serve(&state, &format!("/api/mcp/{name}/tools/{tool}"), &json!({})).await?;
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

enum ServerId {
    Visible,
    Unknown,
    Foreign,
}

const SERVER_ID_TOOL: &str = "not-listed-by-fixture";

async fn call_with_server_id(case: ServerId) -> Result<(Uuid, Value)> {
    const DECOY: &str = "wire-decoy";

    let world = World::new().await?;
    let (peer, address, server) = start_peer().await?;
    let url = format!("http://{address}/rpc");
    world.server(DECOY, "http", Some(&url)).await?;
    let id = match case {
        ServerId::Visible => world.server(SERVER, "http", Some(&url)).await?,
        ServerId::Unknown => Uuid::new_v4(),
        ServerId::Foreign => {
            let id = world.server(SERVER, "http", Some(&url)).await?;
            world
                .db
                .get()
                .await?
                .execute(
                    "UPDATE mcp_servers SET project_id = $1 WHERE id = $2",
                    &[&FOREIGN, &id],
                )
                .await?;
            id
        }
    };
    let state = gateway(&world, address).await?;
    let reply = serve(
        &state,
        CALL_PATH,
        &json!({
            "server_name": DECOY,
            "server_id": id,
            "tool_name": SERVER_ID_TOOL,
            "arguments": "{broken",
        }),
    )
    .await?;

    assert_eq!(reply.status(), StatusCode::OK);
    let body = to_bytes(reply.into_body(), 1 << 20).await?;
    assert_eq!(peer.initialized.load(Ordering::Relaxed), 0);
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
    world.backend.shutdown().await;
    server.abort();
    Ok((id, serde_json::from_slice(&body)?))
}

#[tokio::test]
async fn visible_server_id_takes_precedence_over_the_supplied_name() -> Result<()> {
    let error = "Invalid arguments: expected dict, got string that isn't valid JSON";
    let (_, body) = call_with_server_id(ServerId::Visible).await?;
    assert_eq!(
        body,
        json!({
            "success": false,
            "error": error,
            "error_code": "INVALID_ARGUMENTS",
            "validation_errors": [error],
            "server_name": SERVER,
            "tool_name": SERVER_ID_TOOL,
            "hint": "Review the schema for the accepted arguments.",
        })
    );
    Ok(())
}

#[tokio::test]
async fn unknown_server_id_refuses_without_name_fallback() -> Result<()> {
    let (id, body) = call_with_server_id(ServerId::Unknown).await?;
    assert_eq!(
        body,
        json!({"success": false, "error": format!("Unknown MCP server: '{id}'")})
    );
    Ok(())
}

#[tokio::test]
async fn foreign_server_id_refuses_without_name_fallback() -> Result<()> {
    let (id, body) = call_with_server_id(ServerId::Foreign).await?;
    assert_eq!(
        body,
        json!({"success": false, "error": format!("Unknown MCP server: '{id}'")})
    );
    Ok(())
}

#[tokio::test]
async fn operator_server_id_uses_query_project_without_ambient_context() -> Result<()> {
    let world = World::new().await?;
    let (peer, address, server) = start_peer().await?;
    let id = world
        .server(SERVER, "http", Some(&format!("http://{address}/rpc")))
        .await?;
    let sessions = Arc::new(HubCallerSessions::new(Arc::clone(&world.db)));
    let state = gateway_with_sessions(&world, address, sessions).await?;
    let reply = serve(
        &state,
        &format!("{CALL_PATH}?project_id={PROJECT}"),
        &json!({"server_id": id, "tool_name": "wire_success", "arguments": {}}),
    )
    .await?;
    assert_eq!(reply.status(), StatusCode::OK);
    let body = to_bytes(reply.into_body(), 1 << 20).await?;
    assert!(std::str::from_utf8(&body)?.contains("wire-ok"));
    assert_eq!(peer.calls.load(Ordering::Relaxed), 1);
    world.backend.shutdown().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn operator_server_id_explicit_global_excludes_ambient_project() -> Result<()> {
    let world = World::new().await?;
    let (peer, address, server) = start_peer().await?;
    let id = world
        .server(SERVER, "http", Some(&format!("http://{address}/rpc")))
        .await?;
    let sessions = Arc::new(HubCallerSessions::new(Arc::clone(&world.db)));
    let state = gateway_with_sessions(&world, address, sessions).await?;
    let reply = serve_with_project(
        &state,
        &format!("{CALL_PATH}?scope=global"),
        &json!({"server_id": id, "tool_name": "wire_success", "arguments": {}}),
        Some(PROJECT),
    )
    .await?;
    assert_eq!(reply.status(), StatusCode::OK);
    let body = to_bytes(reply.into_body(), 1 << 20).await?;
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        body,
        json!({"success": false, "error": format!("Unknown MCP server: '{id}'")})
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
    world.backend.shutdown().await;
    server.abort();
    Ok(())
}
