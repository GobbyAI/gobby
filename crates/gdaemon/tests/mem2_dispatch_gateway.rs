//! Replay the dormant Memory slice through the compiled front door.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Response, request::Parts},
};
use gobby_core::{
    admission::{InternalCall, InternalCallError, OutboundRequest},
    family::{BackendStatus, ConfigEpoch, Extensions},
    mcp::{ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer},
    postgres_pool::Pool,
    route_family::BoxFut,
};
use gobby_daemon::front_door::routes::FAMILIES;
use gobby_daemon::mcp::{
    authority::EffectAuthority,
    dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch},
    intercept::{CallerSessions, NativeTools},
    routing::{Backend, BackendTable, ToolKey},
    runtime::NativeRuntime,
    surface::GatewayMount,
};
use gobby_memory::mcp::mem2_tools::Mem2Tools;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch};

use crate::common::channel::channel_database;
use crate::common::fixture_args::fixture_args;
use crate::http_replay::corpus::load_manifest;
use crate::http_replay::mcp_session::{session_call_as, session_door, stub_answer};
use crate::http_replay::{
    Door, Presents, Replay, Transports, classify, no_waivers, observe_on, open_window, v3_manifest,
};
use crate::mcp_runtime::{ContextHandles, no_node_name};

const MEMORY_CASES: [&str; 18] = [
    "memory_graph_ok",
    "memory_graph_counts_ok",
    "memory_graph_entities_ok",
    "memory_graph_neighbors_ok",
    "memory_crossrefs_rebuild_ok",
    "memory_embeddings_reindex_ok",
    "memory_invalidate_ok",
    "memory_reconcile_dry_run_ok",
    "memory_graph_clear_ok",
    "memory_graph_rebuild_ok",
    "memory_graph_rebuild_status_ok",
    "memory_mcp_get_related_memories_ok",
    "memory_mcp_search_knowledge_graph_ok",
    "memory_mcp_recluster_knowledge_graph_entities_ok",
    "memory_mcp_densify_knowledge_graph_cooccurrence_ok",
    "memory_mcp_rebuild_crossrefs_ok",
    "memory_mcp_rebuild_knowledge_graph_ok",
    "memory_mcp_reindex_embeddings_ok",
];

const SEARCH_RECORDING: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/memory_mcp_search_knowledge_graph_ok.json"
));

const MEMORY_SERVER: &str = "gobby-memory";
const SEARCH_TOOL: &str = "search_knowledge_graph";
const DISPATCH_REF: &str = "#41";
const DISPATCH_SESSION: &str = "4b000000-0000-4000-8000-0000000000ab";
const DISPATCH_PROJECT: &str = "4b000000-0000-4000-8000-0000000000cc";

fixture_args!(SearchArguments { "query", "limit" });

struct SearchFamily(Arc<Mem2Tools>);

impl ToolFamily for SearchFamily {
    fn server(&self) -> ToolServer {
        let memory = Arc::clone(&self.0);
        let search = ToolDefinition::new(
            SEARCH_TOOL,
            "Search the knowledge graph backend for entities matching a query.",
            move |context: ToolContext, SearchArguments(arguments)| {
                let memory = Arc::clone(&memory);
                async move {
                    assert!(matches!(context.caller, Some(ToolCaller::ApiKey { .. })));
                    assert_eq!(context.project_id.as_deref(), Some(DISPATCH_PROJECT));
                    memory.invoke(SEARCH_TOOL, &context, arguments).await
                }
            },
        )
        .read_only(true);
        ToolServer::new(MEMORY_SERVER, "Memory dispatch fixture", vec![search])
    }
}

struct DispatchSession(Arc<Pool>);

impl CallerSessions for DispatchSession {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            if reference != DISPATCH_REF || project.is_some_and(|id| id != DISPATCH_PROJECT) {
                return None;
            }
            let authority = EffectAuthority::from_verified(inbound, &self.0)
                .await
                .ok()?;
            Some(
                CallContext::new(DISPATCH_SESSION, Some(DISPATCH_PROJECT.into()))
                    .with_authority(authority),
            )
        })
    }
}

struct SearchPolicy;

impl PreDispatch for SearchPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

struct SessionProbe;

impl InternalCall for SessionProbe {
    fn forward<'a>(
        &'a self,
        _: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let bytes = to_bytes(outbound.body, 1024 * 1024)
                .await
                .expect("session probe body");
            let request: Value = serde_json::from_slice(&bytes).expect("session probe JSON");
            let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": {}});
            Ok(Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(reply.to_string()))
                .expect("session probe response"))
        })
    }
}

async fn relay_stub(
    State(calls): State<Arc<AtomicUsize>>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response<Body> {
    if message["method"] == "tools/call" {
        calls.fetch_add(1, Ordering::Relaxed);
    }
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let reply = json!({"jsonrpc": "2.0", "id": 2, "result": {"content": [], "isError": false}});
    stub_answer(
        &message,
        header("authorization"),
        header("mcp-session-id"),
        &reply,
    )
    .map(Body::new)
}

#[tokio::test]
async fn memory_tools_require_verified_caller_context() {
    let handles = ContextHandles::new(None, ConfigEpoch::unpublished());
    let memory = Mem2Tools::new(handles.context(Extensions::new()));
    let result = memory
        .invoke(
            SEARCH_TOOL,
            &ToolContext::default(),
            json!({"query": "fixture"}),
        )
        .await;
    assert!(result.is_err(), "Memory search requires a verified caller");
}

#[tokio::test]
async fn verified_memory_search_dispatch_matches_python() {
    channel_database(async |database| {
        let (_backend, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        let pool = database.pool()?;
        handles.serve_pool = Some(Arc::clone(&pool));
        let memory = Arc::new(Mem2Tools::new(handles.context(Extensions::new())));
        let registry = ToolRegistry::new(vec![Box::new(SearchFamily(memory))])?;
        let table = BackendTable::new(
            vec![(ToolKey::new(MEMORY_SERVER, SEARCH_TOOL), Backend::Native)],
            Some(Arc::new(SearchPolicy)),
        )
        .expect("explicit test-only native Memory route");
        let mut extensions = Extensions::new();
        extensions.insert(Arc::new(SessionProbe) as Arc<dyn InternalCall>);
        extensions.insert(NativeTools::new(
            registry,
            table,
            Arc::new(DispatchSession(pool)),
        ));
        let context = handles
            .install(extensions, GatewayMount::Native, no_node_name())
            .await;
        assert!(
            context
                .extension::<NativeRuntime>()
                .is_some_and(|runtime| runtime.sessions().is_some()),
            "the native gateway has a session table"
        );
        let door = Door {
            families: GatewayMount::Native.families(FAMILIES),
            context: Some(Arc::new(context)),
            presents: Presents::ReplayKey,
        };
        let recording: Value = serde_json::from_str(SEARCH_RECORDING)?;
        let invocation = json!({
            "tool": "call_tool",
            "arguments": {
                "server_name": MEMORY_SERVER,
                "tool_name": SEARCH_TOOL,
                "arguments": recording["invocation"]["arguments"],
                "session_id": DISPATCH_REF,
            },
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let stub_address = listener.local_addr()?;
        let relayed_calls = Arc::new(AtomicUsize::new(0));
        let backend = Router::new()
            .fallback(relay_stub)
            .with_state(Arc::clone(&relayed_calls));
        let stub = tokio::spawn(async move { axum::serve(listener, backend).await });
        let home = tempfile::tempdir()?;
        let (address, door_task) = session_door(&door, stub_address, home.path()).await;
        let reply = session_call_as(address, &address.to_string(), &invocation).await;
        door_task.abort();
        stub.abort();

        let reply = reply.expect("the admitted Memory tool returns an MCP response");
        assert_eq!(relayed_calls.load(Ordering::Relaxed), 0);
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let tool_payload: Value = serde_json::from_str(
            reply["result"]["content"][0]["text"]
                .as_str()
                .expect("the native tool has a JSON text payload"),
        )?;
        assert_eq!(tool_payload, recording["response"]["result"]);
        Ok(())
    })
    .await
    .expect("isolated Memory dispatch fixture");
}

#[tokio::test]
async fn default_memory_gateway_replays_python_corpus() {
    let cases = load_manifest(&v3_manifest()).expect("the v3 corpus manifest");
    let home = tempfile::tempdir().expect("isolated replay home");
    let window = open_window();
    let transports = Transports::recorded();
    let door = Door::of(&GatewayMount::Proxy.families(FAMILIES));
    let waivers = no_waivers();

    for name in MEMORY_CASES {
        let case = cases
            .iter()
            .find(|case| case.name == name)
            .unwrap_or_else(|| panic!("missing Python recording {name}"));
        let observed = observe_on(case, home.path(), &window, &transports, &door)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        let replay = classify(case, &waivers, &observed, &window)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert!(matches!(replay, Replay::Match), "{name}: {replay:?}");
    }
}
