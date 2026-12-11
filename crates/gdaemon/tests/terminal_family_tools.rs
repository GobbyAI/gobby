use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::Response;
use axum::http::request::Parts;
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions as ContextExtensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::surface::GatewayMount;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::mcp_intercept::{
    FixedKey, FixtureSessions, Probe, SESSION, api_key_owner, auth, send, stub_backend, take,
};
use crate::mcp_runtime::{ContextHandles, no_node_name};

const SERVER: &str = "fixture-terminal";
static CALLER_SESSIONS: FixtureSessions = FixtureSessions;
const TOOLS: [&str; 4] = [
    "capture_output",
    "send_keys",
    "send_wake",
    "terminate_terminal",
];

#[derive(Default)]
struct Effects {
    resolutions: AtomicUsize,
    probes: AtomicUsize,
    policy: AtomicUsize,
    tools: AtomicUsize,
}

struct TerminalDescriptors(Arc<Effects>);

impl ToolFamily for TerminalDescriptors {
    fn server(&self) -> ToolServer {
        let tools = TOOLS
            .into_iter()
            .map(|name| {
                let effects = Arc::clone(&self.0);
                ToolDefinition::new(
                    name,
                    "Fixture terminal tool",
                    move |_: ToolContext, _: Value| {
                        let effects = Arc::clone(&effects);
                        async move {
                            effects.tools.fetch_add(1, Ordering::Relaxed);
                            Ok(json!({"success": true}))
                        }
                    },
                )
            })
            .collect();
        ToolServer::new(SERVER, "Fixture terminal server", tools)
    }
}

impl CallerSessions for Effects {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        self.resolutions.fetch_add(1, Ordering::Relaxed);
        CALLER_SESSIONS.resolve(inbound, reference, project)
    }
}

impl InternalCall for Effects {
    fn forward<'a>(
        &'a self,
        _: &'a Parts,
        _: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            self.probes.fetch_add(1, Ordering::Relaxed);
            Err(InternalCallError::Unavailable)
        })
    }
}

impl PreDispatch for Effects {
    fn deadline(&self) -> Duration {
        Duration::from_millis(200)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            self.policy.fetch_add(1, Ordering::Relaxed);
            Ok(PolicyOutcome::Allow)
        })
    }
}

#[tokio::test]
async fn terminal_tools_relay_when_the_gateway_lacks_an_effective_caller_session() {
    let (backend, relayed) = stub_backend(Arc::default()).await;
    let effects = Arc::new(Effects::default());
    let registry = ToolRegistry::new(vec![Box::new(TerminalDescriptors(Arc::clone(&effects)))])
        .expect("terminal fixture descriptors compose");
    let entries: Vec<_> = TOOLS
        .into_iter()
        .map(|tool| (ToolKey::new(SERVER, tool), Backend::Native))
        .collect();
    let routes = BackendTable::new(entries, Some(Arc::clone(&effects) as Arc<dyn PreDispatch>))
        .expect("terminal fixture routes have policy");
    let mut extensions = ContextExtensions::new();
    extensions.insert(Arc::clone(&effects) as Arc<dyn InternalCall>);
    extensions.insert(NativeTools::new(
        registry,
        routes,
        Arc::clone(&effects) as Arc<dyn CallerSessions>,
    ));
    let (_status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
    let mount = GatewayMount::Native;
    let context = Arc::new(
        ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
            .install(extensions, mount, no_node_name())
            .await,
    );
    let sessions = context
        .extension::<NativeRuntime>()
        .and_then(|runtime| runtime.sessions().cloned())
        .expect("public gateway has an MCP session table");
    let owner = api_key_owner("key-1");
    sessions.admit(SESSION, owner.clone(), &sessions.snapshot());
    assert!(sessions.serves(SESSION, &owner));

    let state = FrontDoorState {
        context,
        ..FrontDoorState::new(
            backend,
            BackendState::Down,
            auth(Arc::new(FixedKey("key-1"))),
        )
    };
    let table = RouteTable::new(&mount.families(FAMILIES), &BTreeMap::new(), &state);
    let door = FrontDoor::new(state, table);

    for (id, (tool, session)) in TOOLS
        .into_iter()
        .flat_map(|tool| [None, Some("#404")].map(|session| (tool, session)))
        .enumerate()
    {
        let mut arguments = json!({"server_name": SERVER, "tool_name": tool, "arguments": {}});
        if let Some(session) = session {
            arguments["session_id"] = json!(session);
        }
        let probe = Probe::post(&json!({
            "jsonrpc": "2.0",
            "id": id + 1,
            "method": "tools/call",
            "params": {"name": "call_tool", "arguments": arguments}
        }));
        let answer = send(&door, &probe).await;
        assert_eq!(answer.status, 200, "{tool} {session:?}");
        assert_eq!(answer.body, probe.relayed(), "{tool} {session:?}");
        assert_eq!(take(&relayed).len(), 1, "{tool} {session:?}");
        assert_eq!(
            effects.resolutions.swap(0, Ordering::Relaxed),
            usize::from(session.is_some()),
            "{tool} {session:?}",
        );
    }
    assert_eq!(effects.probes.load(Ordering::Relaxed), 0);
    assert_eq!(effects.policy.load(Ordering::Relaxed), 0);
    assert_eq!(effects.tools.load(Ordering::Relaxed), 0);
}
