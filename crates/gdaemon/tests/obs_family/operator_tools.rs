use super::*;
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::surface::GatewayMount;

use crate::http_replay::mcp_session::{replay_bearer, session_call_as, session_door, stub_answer};
use crate::http_replay::{Door, Presents};
use crate::mcp_intercept::FixtureSessions;
use crate::mcp_runtime::{ContextHandles, no_node_name};

struct AllowOperatorReads;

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

async fn replay(case_name: &str) -> Result<(Value, Value)> {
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
    let mut extensions = Extensions::new();
    extensions.insert(NativeTools::new(
        registry,
        routes,
        Arc::new(FixtureSessions),
    ));
    extensions.insert(gobby_obs::MetricsStarted(
        Instant::now() - Duration::from_secs(45),
    ));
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
    let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let target = relay.local_addr()?;
    let stub = Router::new().route(
        "/mcp",
        axum::routing::post(|headers: HeaderMap, body: Bytes| async move {
            let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
            let message = serde_json::from_slice(&body).expect("worker gets JSON-RPC");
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
        }),
    );
    let relay_task = tokio::spawn(async move { axum::serve(relay, stub).await });
    let home = tempfile::tempdir()?;
    let (address, door_task) = session_door(&door, target, home.path()).await;
    let reply = observe(address, invocation).await;
    door_task.abort();
    relay_task.abort();
    Ok((reply?, case.fixture["response"].clone()))
}

async fn observe(address: SocketAddr, invocation: &Value) -> Result<Value> {
    if invocation["transport"] == "rest" {
        let server = invocation["server"].as_str().context("recorded server")?;
        let tool = invocation["tool"].as_str().context("recorded tool")?;
        let reply = reqwest::Client::new()
            .post(format!("http://{address}/api/mcp/{server}/tools/{tool}"))
            .header(axum::http::header::AUTHORIZATION, replay_bearer())
            .json(&invocation["arguments"])
            .timeout(Duration::from_secs(10))
            .send()
            .await?;
        Ok(serde_json::from_slice(&reply.bytes().await?)?)
    } else {
        session_call_as(address, &address.to_string(), invocation)
            .await
            .map_err(|error| anyhow::anyhow!("status replay: {error:?}"))
    }
}

#[tokio::test]
async fn hub_stats_operator_matches_the_recording() -> Result<()> {
    let (reply, expected) = replay("obs_hub_stats_operator").await?;
    assert_eq!(reply, expected);
    Ok(())
}

#[tokio::test]
async fn hub_stats_unknown_argument_matches_the_recording() -> Result<()> {
    let (reply, expected) = replay("obs_hub_stats_unknown_argument").await?;
    assert_eq!(reply, expected);
    Ok(())
}

#[tokio::test]
async fn mcp_status_operator_matches_the_recording() -> Result<()> {
    let (reply, expected) = replay("obs_mcp_status_operator").await?;
    assert_eq!(reply["jsonrpc"], expected["jsonrpc"]);
    assert_eq!(reply["id"], expected["id"]);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["content"][0]["type"], "text");
    let mut actual = reply["result"]["structuredContent"].clone();
    for key in ["http_port", "websocket_port", "uptime_seconds"] {
        assert!(actual[key].is_number(), "{key}: {actual}");
        actual[key] = json!("@mask@");
    }
    assert_eq!(actual, expected["result"]["structuredContent"]);
    Ok(())
}
