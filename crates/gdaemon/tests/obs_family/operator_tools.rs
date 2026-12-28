use super::*;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::mcp::compat_client::{CALL_REPLY_MAX_BYTES, CompatClient, LARGE_REPLY_PERMITS};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::preflight::WorkerHandle;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::serve_proxy;
use gobby_daemon::mcp::surface::GatewayMount;
use std::sync::atomic::AtomicUsize;

use crate::http_replay::mcp_session::{replay_bearer, session_call_as, session_door, stub_answer};
use crate::http_replay::{Door, Presents};
use crate::mcp_intercept::FixtureSessions;
use crate::mcp_runtime::{ContextHandles, no_node_name};

struct AllowOperatorReads;

enum Observed {
    Rest { status: StatusCode, bytes: Bytes },
    Mcp(Value),
}

impl PreDispatch for AllowOperatorReads {
    fn deadline(&self) -> Duration {
        gobby_daemon::mcp::preflight::PREFLIGHT_TIMEOUT
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

async fn replay(case_name: &str, operator: bool) -> Result<(Observed, Value, usize)> {
    let case = Case::load(case_name.to_owned())?;
    let db = open_db().await?;
    if case.fixture["seed"].is_array() {
        case.seed(&db).await?;
    }
    let invocation = &case.fixture["invocation"];
    let server = invocation["server"].as_str().context("recorded server")?;
    let tool = invocation["tool"].as_str().context("recorded tool")?;
    let registry = metrics_tools::metric_registry(&db)?;
    let routes = BackendTable::new(
        [(ToolKey::new(server, tool), Backend::Native)],
        Some(Arc::new(AllowOperatorReads)),
    )?;
    let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let target = relay.local_addr()?;
    let fixture_auth = Arc::new(AuthState::new(
        "synthetic-operator-replay".into(),
        None,
        Default::default(),
    )?);
    let internal = InternalCaller::new(FrontDoorState::new(
        target,
        BackendState::Down,
        fixture_auth,
    ));
    let compat = CompatClient::new(internal.clone(), CALL_REPLY_MAX_BYTES, LARGE_REPLY_PERMITS);
    let worker: WorkerHandle = WorkerHandle::new(tokio::sync::watch::channel(None).1);
    let mut extensions = Extensions::new();
    extensions.insert(Arc::new(internal) as Arc<dyn InternalCall>);
    extensions.insert(
        NativeTools::new(registry, routes, Arc::new(FixtureSessions))
            .with_proxy(serve_proxy(worker, compat)),
    );
    extensions.insert(gobby_obs::MetricsStarted(
        Instant::now() - Duration::from_secs(45),
    ));
    extensions.insert(gobby_daemon::mcp::StatusPorts {
        http: 60887,
        websocket: 60888,
    });
    let mount = GatewayMount::Native;
    let (_backend, status) =
        tokio::sync::watch::channel(gobby_core::family::BackendStatus::Starting { pid: 100 });
    let mut handles = ContextHandles::new(Some(status), ConfigEpoch::unpublished());
    handles.serve_pool = Some(Arc::clone(&db.pool));
    let context = handles.install(extensions, mount, no_node_name()).await;
    let door = Door {
        families: mount.families(FAMILIES),
        context: Some(Arc::new(context)),
        presents: Presents::ReplayKey,
    };
    let worker_calls = Arc::new(AtomicUsize::new(0));
    let context_calls = Arc::new(AtomicUsize::new(0));
    let handshakes = Arc::new(AtomicUsize::new(0));
    let observed_rest_calls = Arc::clone(&worker_calls);
    let observed_mcp_calls = Arc::clone(&worker_calls);
    let observed_context_calls = Arc::clone(&context_calls);
    let observed_handshakes = Arc::clone(&handshakes);
    let stub = Router::new()
        .route(
            "/api/internal/mcp-compat/tools/context",
            axum::routing::post(move || {
                observed_context_calls.fetch_add(1, Ordering::Relaxed);
                async { axum::Json(json!({"session_id": null, "project_id": null, "dispatch_project_id": null})) }
            }),
        )
        .route(
            "/mcp",
            axum::routing::post(move |headers: HeaderMap, body: Bytes| {
                let message: Value = serde_json::from_slice(&body).expect("worker gets JSON-RPC");
                match message["method"].as_str() {
                    Some("initialize") => { observed_handshakes.fetch_add(1, Ordering::Relaxed); }
                    Some("tools/call") => { observed_mcp_calls.fetch_add(1, Ordering::Relaxed); }
                    _ => {}
                }
                async move {
                    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
                    let unexpected = json!({"jsonrpc": "2.0", "id": 2, "error": {
                        "code": -32601, "message": "operator tool fell through to the worker"
                    }});
                    stub_answer(
                        &message,
                        header("authorization"),
                        header("mcp-session-id"),
                        &unexpected,
                    )
                    .map(Body::new)
                }
            }),
        )
        .fallback(move || {
            let relay_calls = Arc::clone(&observed_rest_calls);
            async move {
                relay_calls.fetch_add(1, Ordering::Relaxed);
                (
                    StatusCode::BAD_GATEWAY,
                    axum::Json(json!({"error": "operator fixture reached the REST worker"})),
                )
            }
        });
    let relay_task = tokio::spawn(async move { axum::serve(relay, stub).await });
    let home = tempfile::tempdir()?;
    let (address, door_task) = session_door(&door, target, home.path()).await;
    let reply = observe(address, invocation, operator).await;
    door_task.abort();
    relay_task.abort();
    let rest = invocation["transport"] == "rest";
    assert_eq!(
        context_calls.load(Ordering::Relaxed),
        usize::from(operator && rest)
    );
    assert_eq!(
        handshakes.load(Ordering::Relaxed),
        usize::from(operator && !rest)
    );
    Ok((
        reply?,
        case.fixture["response"].clone(),
        worker_calls.load(Ordering::Relaxed),
    ))
}

async fn observe(address: SocketAddr, invocation: &Value, operator: bool) -> Result<Observed> {
    let rest = invocation["transport"] == "rest";
    if !rest && operator {
        return session_call_as(address, &address.to_string(), invocation)
            .await
            .map(Observed::Mcp)
            .map_err(|error| anyhow::anyhow!("status replay: {error:?}"));
    }

    let client = reqwest::Client::new();
    let request = if rest {
        let server = invocation["server"].as_str().context("recorded server")?;
        let tool = invocation["tool"].as_str().context("recorded tool")?;
        client
            .post(format!("http://{address}/api/mcp/{server}/tools/{tool}"))
            .json(&invocation["arguments"])
    } else {
        client
            .post(format!("http://{address}/mcp"))
            .header(
                axum::http::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(
                &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": invocation["tool"], "arguments": invocation["arguments"]
                }}),
            )
    };
    let request = if operator {
        request.header(axum::http::header::AUTHORIZATION, replay_bearer())
    } else {
        request
    };
    let reply = request.timeout(Duration::from_secs(10)).send().await?;
    let status = StatusCode::from_u16(reply.status().as_u16())?;
    Ok(Observed::Rest {
        status,
        bytes: reply.bytes().await?,
    })
}

#[tokio::test]
async fn hub_stats_operator_matches_the_recording() -> Result<()> {
    let (Observed::Rest { status, bytes }, expected, worker_calls) =
        replay("obs_hub_stats_operator", true).await?
    else {
        anyhow::bail!("expected a REST response");
    };
    assert_eq!(
        status,
        StatusCode::OK,
        "worker REST calls: {worker_calls}, response: {bytes:?}"
    );
    assert_eq!(worker_calls, 0);
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, expected);
    Ok(())
}

#[tokio::test]
async fn hub_stats_unknown_argument_matches_the_recording() -> Result<()> {
    let (Observed::Rest { status, bytes }, expected, worker_calls) =
        replay("obs_hub_stats_unknown_argument", true).await?
    else {
        anyhow::bail!("expected a REST response");
    };
    assert_eq!(
        status,
        StatusCode::OK,
        "worker REST calls: {worker_calls}, response: {bytes:?}"
    );
    assert_eq!(worker_calls, 0);
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, expected);
    Ok(())
}

#[tokio::test]
async fn mcp_status_operator_matches_the_recording() -> Result<()> {
    let (Observed::Mcp(reply), expected, worker_calls) =
        replay("obs_mcp_status_operator", true).await?
    else {
        anyhow::bail!("expected an MCP response");
    };
    assert_eq!(reply["jsonrpc"], expected["jsonrpc"]);
    assert_eq!(reply["id"], expected["id"]);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        worker_calls, 0,
        "direct status must not execute in the worker"
    );
    assert_eq!(reply["result"]["content"][0]["type"], "text");
    let mut actual = reply["result"]["structuredContent"].clone();
    assert_eq!(actual["http_port"], 60887);
    assert_eq!(actual["websocket_port"], 60888);
    assert!(
        actual["uptime_seconds"]
            .as_f64()
            .is_some_and(|value| value >= 45.0)
    );
    for key in ["http_port", "websocket_port", "uptime_seconds"] {
        assert!(actual[key].is_number(), "{key}: {actual}");
        actual[key] = json!("@mask@");
    }
    assert_eq!(actual, expected["result"]["structuredContent"]);
    Ok(())
}

#[tokio::test]
async fn hub_stats_rejects_a_request_without_operator_credentials() -> Result<()> {
    let (Observed::Rest { status, .. }, _, worker_calls) =
        replay("obs_hub_stats_unknown_argument", false).await?
    else {
        anyhow::bail!("expected the HTTP refusal");
    };
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(worker_calls, 0);
    Ok(())
}

#[tokio::test]
async fn mcp_status_rejects_a_request_without_operator_credentials() -> Result<()> {
    let (Observed::Rest { status, .. }, _, worker_calls) =
        replay("obs_mcp_status_operator", false).await?
    else {
        anyhow::bail!("expected the HTTP refusal");
    };
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(worker_calls, 0);
    Ok(())
}
