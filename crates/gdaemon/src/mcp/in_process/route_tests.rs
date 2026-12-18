//! The live `/mcp` entry hands the native handler it dispatches the receipt of the verified
//! call it serves, and the receipt ends with the handler's task: at the answer for a call
//! that completes, and only when its task ends for one the wrapper timed out.

use std::path::PathBuf;

use axum::http::Response;
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{
    BackendStatus, ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel,
};
use gobby_core::route_family::RouteFamily;
use gobby_memory::{MemoryFamily, mcp::descriptors::descriptors};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use gobby_workflows::definitions::ToolScope;
use gobby_workflows::event::SessionSource;
use tokio::sync::{Notify, watch};

use super::*;
use crate::mcp::cancel::{CallEntry, EntryCall, Registry as CancelRegistry, Upstream};
use crate::mcp::dispatch::ToolScopeEvaluation;
use crate::mcp::in_process::memory::MemoryWriteFamily;
use crate::mcp::in_process::{
    DecisionsFamily, bind_native_dispatch, dispatch, dispatch_memory_write, dispatch_tool_scope,
    memory_write_policy, shared_dispatch,
};
use crate::mcp::intercept::{self, Interception};
use crate::mcp::registry_hook::{NativeToolsSlot, fill_native_tools};
use crate::mcp::resolve::{AliasTable, PROXY_NAMESPACE};
use crate::mcp::runtime::{self, NativeRuntime};
use crate::mcp::session::OwnerKey;

const CARRIER: &str = "fixture-carrier";
/// A synthetic alias of [`CARRIER`] in the fixture's alias table.
const CARRIER_ALIAS: &str = "fixture-carrier-alias";
const MCP_SESSION: &str = "fixture-mcp-session";
const DISPATCH_PROJECT: &str = "5e000000-0000-4000-8000-0000000000c1";

fn carrier_call(tool: &str) -> CanonicalCall {
    CanonicalCall {
        server: CARRIER.into(),
        tool: tool.into(),
        arguments: Map::new(),
    }
}

/// The wait tool the wrapper contract names, whose call the wrapper times out.
fn wait_tool() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let contract: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../gmcp/contracts/mcp_wrapper.v1.json"
        )))
        .expect("the wrapper contract");
        contract["wait_tool_names"][0]
            .as_str()
            .expect("a wait tool name")
            .to_owned()
    })
}

/// What one handler was given, the carrier aside.
#[derive(Clone, Debug, PartialEq)]
struct Handled {
    tool: &'static str,
    caller: Option<ToolCaller>,
    session_id: Option<String>,
    project_id: Option<String>,
    principal: Option<String>,
    tool_scope: Option<ToolScope>,
    memory_write_restricted: Result<bool, PolicyError>,
}

#[derive(Default)]
struct Probe {
    /// The bag's slot: the table the handlers' nested calls go through.
    slot: NativeToolsSlot,
    handled: Mutex<Vec<Handled>>,
    carriers: Mutex<Vec<Option<DispatchAuthority>>>,
    nested: Mutex<Vec<Result<Value, InProcessDispatchError>>>,
    started: Notify,
    release: Notify,
}

impl Probe {
    fn note(&self, tool: &'static str, ctx: &ToolContext) {
        let tool_scope = (|| {
            let authority = ctx.dispatch_authority.as_ref()?;
            let session = ctx.session_id.as_deref()?;
            let project = ctx.project_id.as_deref()?;
            let call = carrier_call(tool);
            if tool == "relay" {
                assert_eq!(
                    dispatch_tool_scope(authority, MCP_SESSION, project, &call),
                    None
                );
                assert_eq!(
                    dispatch_tool_scope(authority, session, DISPATCH_PROJECT, &call),
                    None
                );
                for mismatch in [
                    CanonicalCall {
                        server: "fixture-other-server".into(),
                        ..call.clone()
                    },
                    carrier_call("echo"),
                    CanonicalCall {
                        arguments: Map::from_iter([("fixture".into(), json!(true))]),
                        ..call.clone()
                    },
                ] {
                    assert_eq!(
                        dispatch_tool_scope(authority, session, project, &mismatch),
                        None
                    );
                    assert!(matches!(
                        memory_write_policy(ctx, &mismatch),
                        Err(PolicyError::Refused)
                    ));
                }
                let wrong_identity = ToolContext {
                    session_id: Some(MCP_SESSION.into()),
                    ..ctx.clone()
                };
                assert!(matches!(
                    memory_write_policy(&wrong_identity, &call),
                    Err(PolicyError::Refused)
                ));
            }
            if tool == "echo" {
                assert_eq!(
                    dispatch_tool_scope(authority, session, project, &carrier_call("relay")),
                    None,
                    "the nested handler cannot read the outer decision"
                );
            }
            dispatch_tool_scope(authority, session, project, &call)
        })();
        self.handled.lock().expect("handled").push(Handled {
            tool,
            caller: ctx.caller.clone(),
            session_id: ctx.session_id.clone(),
            project_id: ctx.project_id.clone(),
            principal: ctx.principal.clone(),
            tool_scope,
            memory_write_restricted: memory_write_policy(ctx, &carrier_call(tool))
                .map(|policy| matches!(policy, gobby_memory::MemoryWritePolicy::Restrict)),
        });
        self.carriers
            .lock()
            .expect("carriers")
            .push(ctx.dispatch_authority.clone());
    }

    /// One nested call to `echo` under `carrier`, recorded.
    async fn nest(&self, carrier: Option<DispatchAuthority>) {
        let nested = match carrier {
            Some(carrier) => echo(&self.slot, &carrier).await,
            None => Err(InProcessDispatchError::Unauthorized),
        };
        self.nested.lock().expect("nested").push(nested);
    }

    fn handled(&self) -> Vec<Handled> {
        self.handled.lock().expect("handled").clone()
    }

    fn carrier(&self, index: usize) -> DispatchAuthority {
        self.carriers.lock().expect("carriers")[index]
            .clone()
            .expect("the handler was given a carrier")
    }

    fn nested(&self) -> Vec<Result<Value, InProcessDispatchError>> {
        self.nested.lock().expect("nested").clone()
    }
}

async fn echo(
    dispatcher: &dyn InProcessDispatch,
    carrier: &DispatchAuthority,
) -> Result<Value, InProcessDispatchError> {
    dispatcher.call(CARRIER, "echo", Map::new(), carrier).await
}

/// Waits for the probe's handler to start, failing at once with the answer of a `call` that
/// finished first, so a call that never reaches its handler cannot hang the test.
async fn handler_started<T: std::fmt::Debug>(probe: &Probe, call: &mut tokio::task::JoinHandle<T>) {
    tokio::select! {
        () = probe.started.notified() => {}
        finished = call => panic!("the call finished before its handler started: {finished:?}"),
    }
}

/// Yields until the invocation behind `carrier` has dropped its receipt, which its task does
/// as it ends.
async fn released(carrier: &DispatchAuthority) {
    for _ in 0..10_000 {
        if carrier
            .receipt::<crate::mcp::in_process::Lease>()
            .and_then(|lease| lease.0.upgrade())
            .is_none()
        {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the invocation never released its receipt");
}

#[derive(Deserialize, JsonSchema)]
struct WaitArgs {
    #[serde(default)]
    timeout: Option<f64>,
}

struct CarrierFamily(Arc<Probe>);

impl ToolFamily for CarrierFamily {
    fn server(&self) -> ToolServer {
        let probe = Arc::clone(&self.0);
        let relay = ToolDefinition::new(
            "relay",
            "Calls echo under its carrier",
            move |ctx: ToolContext, _args: RecordArgs| {
                let probe = Arc::clone(&probe);
                async move {
                    probe.note("relay", &ctx);
                    probe.nest(ctx.dispatch_authority.clone()).await;
                    Ok::<Value, ToolError>(json!({"relayed": true}))
                }
            },
        );
        let probe = Arc::clone(&self.0);
        let echo = ToolDefinition::new(
            "echo",
            "Records its context",
            move |ctx: ToolContext, _args: RecordArgs| {
                let probe = Arc::clone(&probe);
                async move {
                    probe.note("echo", &ctx);
                    Ok::<Value, ToolError>(json!({"echo": true}))
                }
            },
        );
        let probe = Arc::clone(&self.0);
        let wait = ToolDefinition::new(
            wait_tool(),
            "Parks until released, then calls echo under its carrier",
            move |ctx: ToolContext, args: WaitArgs| {
                let probe = Arc::clone(&probe);
                async move {
                    probe.note("wait", &ctx);
                    probe.started.notify_one();
                    probe.release.notified().await;
                    probe.nest(ctx.dispatch_authority.clone()).await;
                    Ok::<Value, ToolError>(json!({"released": args.timeout}))
                }
            },
        );
        ToolServer::new(CARRIER, "Fixture carrier family", vec![relay, echo, wait])
    }
}

/// The policy pass as the preflight runs it: an allow authorizes the call's verified
/// authority under an overridden session and a dispatch project of its own.
struct Scoping;

impl PreDispatch for Scoping {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            let authority = ctx.effect_authority.clone().ok_or(PolicyError::Refused)?;
            let scope = AuthorizedScope::new(
                authority,
                Some(OTHER_SESSION.into()),
                Some(PROJECT.into()),
                Some(DISPATCH_PROJECT.into()),
            );
            ctx.authorized_scope
                .set(scope)
                .map_err(|_| PolicyError::Refused)?;
            Ok(PolicyOutcome::Allow)
        })
    }
}

/// The caller's session, carrying the authority the request verified.
struct Verified(Pool);

struct AgentScopePolicy {
    pending_scope: bool,
    relay_scope: ToolScopeEvaluation,
    classified_call: CanonicalCall,
    rewrite: bool,
}

impl PreDispatch for AgentScopePolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(2)
    }

    fn before<'a>(
        &'a self,
        context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            let authority = context
                .effect_authority
                .clone()
                .ok_or(PolicyError::Refused)?;
            context
                .authorized_scope
                .set(AuthorizedScope::new(
                    authority,
                    Some(context.session_id.clone()),
                    context.project_id.clone(),
                    context.project_id.clone(),
                ))
                .map_err(|_| PolicyError::Refused)?;
            if self.rewrite {
                return Ok(PolicyOutcome::Rewrite {
                    server: self.classified_call.server.clone(),
                    tool: self.classified_call.tool.clone(),
                    arguments: self.classified_call.arguments.clone(),
                });
            }
            Ok(PolicyOutcome::Allow)
        })
    }

    fn evaluate_tool_scope<'a>(
        &'a self,
        context: &'a CallContext,
        _caller: &'a crate::mcp::in_process::VerifiedScopeCaller<'_>,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<ToolScopeEvaluation, PolicyError>> {
        Box::pin(async move {
            if self.pending_scope {
                return std::future::pending().await;
            }
            let caller = context
                .effect_authority
                .as_ref()
                .ok_or(PolicyError::Refused)?
                .tool_caller();
            if caller == expected_caller(&agent_bearer())
                && context.session_id == SESSION
                && context.project_id.as_deref() == Some(PROJECT)
                && call == &self.classified_call
            {
                Ok(self.relay_scope)
            } else {
                Ok(ToolScopeEvaluation::NotEvaluated)
            }
        })
    }
}

struct UnusedUpstream;

impl Upstream for UnusedUpstream {
    fn send<'a>(
        &'a self,
        _inbound: &'a Parts,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        panic!("the fixture dispatches its echo tool natively")
    }
}

impl CallerSessions for Verified {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let authority = EffectAuthority::from_verified(inbound, &self.0)
                .await
                .ok()?;
            Some(CallContext::new(SESSION, Some(PROJECT.into())).with_authority(authority))
        })
    }
}

/// The internal-call leg the runtime needs before it builds its session table. The table
/// pings the backend before it serves a call on an admitted session, so this answers every
/// forwarded message with an empty result under the message's own id.
struct LiveSession;

impl InternalCall for LiveSession {
    fn forward<'a>(
        &'a self,
        _: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let bytes = to_bytes(outbound.body, usize::MAX)
                .await
                .expect("the forwarded body");
            let message: Value = serde_json::from_slice(&bytes).expect("a JSON-RPC message");
            let answer = json!({"jsonrpc": "2.0", "id": message["id"], "result": {}});
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(answer.to_string()))
                .expect("a ping answer"))
        })
    }
}

fn context(
    extensions: Extensions,
    backend: Option<watch::Receiver<BackendStatus>>,
    serve_pool: Option<Arc<Pool>>,
) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend,
        lease: None,
        budget: None,
        serve_pool,
        config,
        home: PathBuf::new(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// The native gateway over the carrier family, with the bag's slot filled as serve fills
/// it, and an MCP session the API-key caller owns.
struct Gateway {
    probe: Arc<Probe>,
    ctx: FamilyContext,
    runtime: Arc<NativeRuntime>,
    /// Keeps the backend watch the runtime's session table follows open.
    _status: watch::Sender<BackendStatus>,
}

impl Gateway {
    async fn new() -> Self {
        Self::with_policy(Arc::new(Scoping)).await
    }

    async fn with_policy(policy: Arc<dyn PreDispatch>) -> Self {
        Self::with_decisions(policy, None).await
    }

    async fn with_decisions(policy: Arc<dyn PreDispatch>, ai: Option<Arc<AiState>>) -> Self {
        Self::with_entries(policy, ai, Vec::new()).await
    }

    /// The gateway with `extra` table entries beside the carrier's.
    async fn with_entries(
        policy: Arc<dyn PreDispatch>,
        ai: Option<Arc<AiState>>,
        extra: Vec<(ToolKey, Backend)>,
    ) -> Self {
        let probe = Arc::new(Probe::default());
        let mut families: Vec<Box<dyn ToolFamily>> =
            vec![Box::new(CarrierFamily(Arc::clone(&probe)))];
        let mut entries = Vec::from(
            ["relay", "echo", wait_tool()]
                .map(|tool| (ToolKey::new(CARRIER, tool), Backend::Native)),
        );
        entries.extend(extra);
        if let Some(ai) = ai {
            families.push(Box::new(DecisionsFamily::new(ai)));
            entries.push((
                ToolKey::new(DecisionsFamily::SERVER, DecisionsFamily::EVALUATE),
                Backend::Native,
            ));
        }
        let registry = ToolRegistry::new(families).expect("the fixture registry");
        let table = BackendTable::new(entries, Some(policy))
            .expect("the carrier table")
            .with_aliases(
                AliasTable::new([(CARRIER_ALIAS.into(), CARRIER.into())])
                    .expect("a single-hop alias table"),
            );
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(Verified(failing_pool())) as Arc<dyn CallerSessions>,
        );
        let mut extensions = Extensions::new();
        extensions.insert(tools);
        extensions.insert(probe.slot.clone());
        extensions.insert(Arc::new(LiveSession) as Arc<dyn InternalCall>);
        let (status, backend) = watch::channel(BackendStatus::Starting { pid: 100 });
        let started = context(extensions.clone(), Some(backend.clone()), None);
        let runtime = runtime::start(
            &started,
            "127.0.0.1",
            GatewayMount::Native,
            Arc::new(|| None),
        )
        .await;
        extensions.insert(runtime);
        let ctx = context(extensions, Some(backend), None);
        fill_native_tools(&ctx);
        let runtime = ctx
            .extension::<NativeRuntime>()
            .expect("the runtime is installed");
        let sessions = runtime.sessions().expect("the session table");
        let owner = OwnerKey::of(&admitted(&api_key()).extensions).expect("an API-key owner");
        sessions.admit(MCP_SESSION, owner, &sessions.snapshot());
        Self {
            probe,
            ctx,
            runtime,
            _status: status,
        }
    }

    /// A `tools/call` of `tool` on `/mcp` from the verified API-key caller, answered whole.
    async fn call(runtime: Arc<NativeRuntime>, tool: &str, arguments: Value) -> String {
        Self::native_reply(&runtime, Self::request(CARRIER, tool, arguments)).await
    }

    fn request(server: &str, tool: &str, arguments: Value) -> Request<Body> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "call_tool", "arguments": {
                "server_name": server,
                "tool_name": tool,
                "arguments": arguments,
                "session_id": SESSION,
            }},
        })
        .to_string();
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header("host", "127.0.0.1:60887")
            .header("origin", "http://localhost:5173")
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("content-length", body.len())
            .header("mcp-session-id", MCP_SESSION)
            .header("mcp-protocol-version", "2025-06-18")
            .body(Body::from(body))
            .expect("an /mcp request");
        let caller = api_key();
        let extensions = request.extensions_mut();
        extensions.insert(Admission::Admitted(caller.clone()));
        extensions.insert(credential(&caller).expect("an API-key credential"));
        request
    }

    async fn native_reply(runtime: &NativeRuntime, request: Request<Body>) -> String {
        let Interception::Native(response) = intercept::intercept(runtime, request).await else {
            panic!("the verified call is served natively")
        };
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the answer body");
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

const DECISION_ORIGIN: &str = "http://127.0.0.1:9";

struct DecisionReplay {
    requests: Mutex<Vec<Value>>,
    budgets: Mutex<Vec<(Duration, Duration)>>,
    response: Value,
    response_delay: Duration,
}

impl AiHost for DecisionReplay {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let path = request
                .url
                .strip_prefix(DECISION_ORIGIN)
                .expect("the fixture endpoint");
            self.requests.lock().expect("recorded requests").push(json!({
                "method": request.method.as_str(),
                "path": path,
                "content_type": request.headers["content-type"].to_str().expect("JSON content type"),
                "body": serde_json::from_slice::<Value>(&request.body).expect("decision request JSON"),
            }));
            self.budgets
                .lock()
                .expect("recorded budgets")
                .push((request.timeouts.connect, request.timeouts.read));
            if !self.response_delay.is_zero() {
                tokio::time::sleep(self.response_delay).await;
            }
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: self.response.to_string().into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the decision binding must not run a command")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

impl SecretSource for DecisionReplay {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the synthetic binding must not open a sealed value")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("the synthetic binding must not resolve a secret")
    }
}

fn decision_capture(source: &str) -> Value {
    serde_json::from_str(source).expect("recorded decision contract")
}

fn decision_replay_state(
    config: Option<Arc<AiConfigSnapshot>>,
    host: &Arc<DecisionReplay>,
) -> Arc<AiState> {
    let (_, config) = watch::channel(config);
    AiState::new(config, Arc::clone(host) as _, Arc::clone(host) as _)
}

fn decision_request(recording: &Value) -> Request<Body> {
    let invocation = &recording["invocation"];
    Gateway::request(
        invocation["server"].as_str().expect("recorded server"),
        invocation["tool"].as_str().expect("recorded tool"),
        invocation["arguments"].clone(),
    )
}

fn decision_mcp_result(reply: &str) -> Value {
    let data = reply
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("MCP event data");
    let mut response: Value = serde_json::from_str(data).expect("MCP event JSON");
    response["result"].take()
}

async fn configured_decision_replay(
    response_delay: Duration,
) -> (Gateway, Arc<DecisionReplay>, Value) {
    let recording = decision_capture(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/catalog_ai_decisions_noul.json"
    )));
    let manifest = decision_capture(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/manifest.json"
    )));
    let group =
        &manifest["groups"]["catalog_ai"][recording["group"].as_str().expect("recorded group")];
    let mut active_values = group["config"]
        .as_object()
        .expect("recorded config")
        .clone();
    active_values.retain(|key, _| key.starts_with("ai.decisions."));
    active_values.insert("ai.decisions.api_base".into(), json!(DECISION_ORIGIN));
    active_values.insert("ai.decisions.timeout_seconds".into(), json!(2));
    active_values.insert("ai.decisions.failure_cooldown_seconds".into(), json!(60));
    let document = serde_json::from_value(json!({
        "active_values": active_values,
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
    }))
    .expect("active decision config");
    let config = Arc::new(
        AiConfigSnapshot::from_active(
            ActiveState {
                revision: 1,
                document,
            },
            "decision-mcp-replay",
        )
        .expect("decision snapshot"),
    );
    let host = Arc::new(DecisionReplay {
        requests: Mutex::new(Vec::new()),
        budgets: Mutex::new(Vec::new()),
        response: group["loopback_fakes"]["decision"]["replies"][0]["body"].clone(),
        response_delay,
    });
    let ai = decision_replay_state(Some(config), &host);
    let gateway = Gateway::with_decisions(Arc::new(Scoping), Some(ai)).await;
    (gateway, host, recording)
}

#[tokio::test]
async fn explicitly_bound_decisions_replay_the_recorded_answer() {
    let (gateway, host, recording) = configured_decision_replay(Duration::ZERO).await;

    let reply = Gateway::native_reply(&gateway.runtime, decision_request(&recording)).await;
    let result = decision_mcp_result(&reply);
    assert_eq!(result["isError"], false, "{reply}");
    let answer = result["content"][0]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    assert_eq!(
        answer.as_ref(),
        Some(&recording["response"]["result"]),
        "{reply}"
    );
    let observed = host.requests.lock().expect("observed decision requests");
    let expected = &recording["side_effects"][0]["recorded"][0];
    assert_eq!(
        *observed,
        [json!({
            "method": expected["method"],
            "path": expected["path"],
            "content_type": expected["content_type"],
            "body": expected["body"],
        })]
    );
}

#[tokio::test(start_paused = true)]
async fn decisions_caller_timeout_caps_the_endpoint_without_opening_cooldown() {
    let (gateway, host, recording) = configured_decision_replay(Duration::from_millis(1500)).await;
    let mut invocation = recording.clone();
    invocation["invocation"]["arguments"]["timeout_seconds"] = json!(1);

    let short = Gateway::native_reply(&gateway.runtime, decision_request(&invocation)).await;
    let result = decision_mcp_result(&short);
    assert_eq!(result["isError"], true, "{short}");
    assert!(short.contains("no answer within 1s"), "{short}");

    let default = Gateway::native_reply(&gateway.runtime, decision_request(&recording)).await;
    assert_eq!(decision_mcp_result(&default)["isError"], false, "{default}");

    invocation["invocation"]["arguments"]["timeout_seconds"] = json!(3);
    let wider = Gateway::native_reply(&gateway.runtime, decision_request(&invocation)).await;
    assert_eq!(decision_mcp_result(&wider)["isError"], false, "{wider}");

    let short = Duration::from_secs(1);
    let endpoint = Duration::from_secs(2);
    assert_eq!(
        *host.budgets.lock().expect("observed decision budgets"),
        [(short, short), (endpoint, endpoint), (endpoint, endpoint)],
    );
}

#[tokio::test]
async fn decisions_refuse_invalid_caller_timeouts_before_transport() {
    let (gateway, host, mut invocation) = configured_decision_replay(Duration::ZERO).await;
    for (timeout, detail) in [
        (json!(true), "timeout_seconds must be a number"),
        (json!("1"), "timeout_seconds must be a number"),
        (json!(0), "timeout_seconds must be finite and above 0"),
        (json!(-1), "timeout_seconds must be finite and above 0"),
    ] {
        invocation["invocation"]["arguments"]["timeout_seconds"] = timeout;
        let reply = Gateway::native_reply(&gateway.runtime, decision_request(&invocation)).await;
        let result = decision_mcp_result(&reply);
        assert_eq!(result["isError"], true, "{reply}");
        assert_eq!(
            result["content"][0]["text"],
            format!("Error: invalid_request: {detail}"),
            "{reply}"
        );
    }
    assert!(host.requests.lock().expect("observed requests").is_empty());
}

async fn unconfigured_decision_replay() -> (Gateway, Arc<DecisionReplay>, Value) {
    let recording = decision_capture(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/catalog_ai_decisions_unconfigured.json"
    )));
    let host = Arc::new(DecisionReplay {
        requests: Mutex::new(Vec::new()),
        budgets: Mutex::new(Vec::new()),
        response: Value::Null,
        response_delay: Duration::ZERO,
    });
    let ai = decision_replay_state(None, &host);
    let gateway = Gateway::with_decisions(Arc::new(Scoping), Some(ai)).await;
    (gateway, host, recording)
}

#[tokio::test]
async fn decisions_replay_unconfigured_without_dialing() {
    let (gateway, host, recording) = unconfigured_decision_replay().await;

    let reply = Gateway::native_reply(&gateway.runtime, decision_request(&recording)).await;
    let result = decision_mcp_result(&reply);
    let error = recording["response"]["error"]
        .as_str()
        .expect("recorded error");
    assert_eq!(
        result,
        json!({
            "isError": true,
            "content": [{"type": "text", "text": format!("Error: {error}")}],
        })
    );
    assert!(
        host.requests
            .lock()
            .expect("observed decision requests")
            .is_empty()
    );
}

#[tokio::test]
async fn decisions_validate_nested_questions_before_configuration() {
    let (gateway, host, mut recording) = unconfigured_decision_replay().await;
    recording["invocation"]["arguments"]["questions"] = json!({
        "fixture": {"type": "noul", "instructions": "  "},
    });

    let reply = Gateway::native_reply(&gateway.runtime, decision_request(&recording)).await;
    assert_eq!(
        decision_mcp_result(&reply),
        json!({
            "isError": true,
            "content": [{"type": "text", "text": "Error: invalid_request: instructions must be non-empty text"}],
        }),
        "{reply}"
    );
    assert!(host.requests.lock().expect("observed requests").is_empty());
}

#[tokio::test]
async fn decisions_validate_choice_options_before_instructions() {
    let (gateway, host, mut recording) = unconfigured_decision_replay().await;
    recording["invocation"]["arguments"]["questions"] = json!({
        "fixture": {
            "type": "choice",
            "criteria": {"first": " ", "second": "valid text"},
            "instructions": " ",
        },
    });

    let reply = Gateway::native_reply(&gateway.runtime, decision_request(&recording)).await;
    let result = decision_mcp_result(&reply);
    assert_eq!(result["isError"], true, "{reply}");
    assert_eq!(
        result["content"][0]["text"],
        "Error: invalid_request: choice options need non-empty keys and text",
        "{reply}"
    );
    assert!(host.requests.lock().expect("observed requests").is_empty());
}

#[tokio::test]
async fn an_installed_native_gateway_relays_decisions_without_the_explicit_binding() {
    let recording = decision_capture(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/catalog_ai_decisions_unconfigured.json"
    )));
    let gateway = Gateway::new().await;
    let result = intercept::intercept(&gateway.runtime, decision_request(&recording)).await;
    assert!(matches!(result, Interception::Relay(_)));
}

fn handled(tool: &'static str) -> Handled {
    Handled {
        tool,
        caller: Some(expected_caller(&api_key())),
        session_id: Some(OTHER_SESSION.into()),
        project_id: Some(DISPATCH_PROJECT.into()),
        principal: Some("operator".into()),
        tool_scope: None,
        memory_write_restricted: Err(PolicyError::Refused),
    }
}

async fn call_agent_tool(gateway: &Gateway, tool: &str) -> Option<Value> {
    let tools = gateway.runtime.tools().expect("the gateway tools");
    let cancel = gateway
        .runtime
        .cancel()
        .expect("the gateway cancel registry");
    let entry = CallEntry::new(
        Arc::clone(tools),
        Arc::clone(cancel),
        Arc::new(UnusedUpstream),
    );
    let caller = agent_bearer();
    let inbound = admitted(&caller);
    entry
        .call(EntryCall {
            inbound: &inbound,
            scope: None,
            call_id: None,
            session_ref: SESSION,
            project: Some(PROJECT),
            call: carrier_call(tool),
        })
        .await
}

#[tokio::test]
async fn the_verified_agent_handler_receives_the_canonical_tool_scope() {
    let gateway = Gateway::with_policy(Arc::new(AgentScopePolicy {
        pending_scope: false,
        relay_scope: ToolScopeEvaluation::Decision(ToolScope::Restrict),
        classified_call: carrier_call("relay"),
        rewrite: false,
    }))
    .await;
    assert_eq!(
        call_agent_tool(&gateway, "relay").await,
        Some(json!({"relayed": true}))
    );
    let expected = Handled {
        tool: "relay",
        caller: Some(expected_caller(&agent_bearer())),
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        principal: None,
        tool_scope: Some(ToolScope::Restrict),
        memory_write_restricted: Ok(true),
    };
    let carrier = gateway.probe.carrier(0);
    released(&carrier).await;
    assert_eq!(
        dispatch_tool_scope(&carrier, SESSION, PROJECT, &carrier_call("relay")),
        None
    );
    assert_eq!(
        gateway.probe.handled(),
        [
            expected.clone(),
            Handled {
                tool: "echo",
                tool_scope: None,
                memory_write_restricted: Err(PolicyError::Refused),
                ..expected
            }
        ],
        "the canonical handler sees the independently evaluated typed scope"
    );
}

#[tokio::test]
async fn memory_write_policy_requires_a_live_supported_classification() {
    for (relay_scope, expected) in [
        (ToolScopeEvaluation::NoMatch, Ok(false)),
        (ToolScopeEvaluation::NotEvaluated, Err(PolicyError::Refused)),
        (
            ToolScopeEvaluation::Decision(ToolScope::VisibleGlobal),
            Err(PolicyError::Refused),
        ),
    ] {
        let gateway = Gateway::with_policy(Arc::new(AgentScopePolicy {
            pending_scope: false,
            relay_scope,
            classified_call: carrier_call("relay"),
            rewrite: false,
        }))
        .await;
        assert_eq!(
            call_agent_tool(&gateway, "relay").await,
            Some(json!({"relayed": true}))
        );
        let handled = gateway.probe.handled();
        assert_eq!(handled[0].memory_write_restricted, expected);
        assert_eq!(handled[0].tool_scope, None);
        assert_eq!(
            handled[1].memory_write_restricted,
            Err(PolicyError::Refused)
        );

        let carrier = gateway.probe.carrier(0);
        released(&carrier).await;
        let context = ToolContext {
            session_id: Some(SESSION.into()),
            project_id: Some(PROJECT.into()),
            caller: Some(expected_caller(&agent_bearer())),
            dispatch_authority: Some(carrier),
            ..ToolContext::default()
        };
        assert!(matches!(
            memory_write_policy(&context, &carrier_call("relay")),
            Err(PolicyError::Refused)
        ));
    }
}

#[tokio::test]
async fn the_memory_write_policy_accepts_an_exact_visible_global_decision() {
    let call = CanonicalCall {
        server: "gobby-memory".into(),
        tool: "update_memory".into(),
        arguments: Map::from_iter([
            ("memory_id".into(), json!(Uuid::from_u128(801))),
            ("tags".into(), json!(["fixture"])),
        ]),
    };
    let (bound, tool_context) = bind_visible_global_fixture(&call)
        .await
        .expect("bind exact write");
    let result = memory_write_policy(&tool_context, &call).map(|_| ());
    assert_eq!(result, Ok(()), "exact visible-global policy is accepted");
    assert!(matches!(
        memory_write_policy(&tool_context, &call),
        Ok(gobby_memory::MemoryWritePolicy::VisibleGlobal)
    ));
    assert_eq!(
        dispatch_tool_scope(bound.authority(), SESSION, PROJECT, &call),
        None
    );

    let mut other_arguments = call.clone();
    other_arguments
        .arguments
        .insert("tags".into(), json!(["other"]));
    assert!(matches!(
        memory_write_policy(&tool_context, &other_arguments),
        Err(PolicyError::Refused)
    ));
    let gateway = Gateway::new().await;
    assert_eq!(
        echo(&gateway.probe.slot, bound.authority()).await,
        Ok(json!({"echo": true}))
    );
    let nested_context = ToolContext {
        dispatch_authority: Some(gateway.probe.carrier(0)),
        ..tool_context.clone()
    };
    assert!(matches!(
        memory_write_policy(&nested_context, &call),
        Err(PolicyError::Refused)
    ));
    drop(bound);
    assert!(matches!(
        memory_write_policy(&tool_context, &call),
        Err(PolicyError::Refused)
    ));
}

#[tokio::test]
async fn memory_registry_exposes_the_seven_canonical_write_descriptors() {
    let registry = memory_registry(Arc::new(MemoryFamily::record_fixture()));
    let names: Vec<_> = registry
        .tools(MemoryWriteFamily::SERVER)
        .map(|tool| tool.name())
        .collect();
    assert_eq!(
        names,
        [
            "create_memory",
            "update_memory",
            "delete_memory",
            "restore_memory",
            "promote_memory_to_global",
            "demote_memory_from_global",
            "move_memory",
        ],
        "the dormant registry exposes the canonical Memory write inventory"
    );
    for descriptor in descriptors()
        .into_iter()
        .filter(|descriptor| MemoryFamily::is_write_tool(descriptor.name))
    {
        let tool = registry
            .tool(MemoryWriteFamily::SERVER, descriptor.name)
            .expect("registered write descriptor");
        assert_eq!(tool.definition_hash(), descriptor.definition_hash());
        assert_eq!(tool.input_schema(), &descriptor.input_schema);
    }
    let invalid = intercept::invoke(
        &registry,
        MemoryWriteFamily::SERVER,
        "update_memory",
        ToolContext::default(),
        json!({"memory_id": 42}),
        None,
    )
    .await;
    assert!(matches!(invalid, intercept::Invoked::Refused(_)));
}

fn memory_registry(memory: Arc<MemoryFamily>) -> ToolRegistry {
    ToolRegistry::new(vec![Box::new(MemoryWriteFamily::new(memory))])
        .expect("construct the dormant Memory registry")
}

macro_rules! memory_recording {
    ($name:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/memory_mcp_",
            $name,
            ".json"
        ))
    };
}

macro_rules! memory_seed {
    ($name:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/seeds/memory_mcp_",
            $name,
            ".sql"
        ))
    };
}

fn recorded_memory_call(recording: &str) -> (CanonicalCall, Value) {
    let fixture: Value = serde_json::from_str(recording).expect("recorded Python case");
    let call = CanonicalCall {
        server: MemoryWriteFamily::SERVER.into(),
        tool: fixture["invocation"]["tool"].as_str().expect("tool").into(),
        arguments: fixture["invocation"]["arguments"]
            .as_object()
            .expect("arguments")
            .clone(),
    };
    (call, fixture["response"].clone())
}

async fn memory_gateway_store(hub: &Hub) -> (Arc<MemoryFamily>, Arc<Pool>) {
    let project = PROJECT.parse::<Uuid>().expect("fixture project UUID");
    hub.client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'memory-gateway')",
            &[&project],
        )
        .await
        .expect("caller project");
    let pool = Arc::new(hub_pool(hub.url()));
    let memory = Arc::new(MemoryFamily::record_fixture());
    let family_context = context(Extensions::new(), None, Some(Arc::clone(&pool)));
    RouteFamily::<()>::start(memory.as_ref(), &family_context)
        .await
        .expect("start the isolated Memory store");
    (memory, pool)
}

async fn call_memory_entry(
    memory: &Arc<MemoryFamily>,
    call: CanonicalCall,
    backend: Backend,
    upstream: Arc<dyn Upstream>,
) -> Value {
    let policy = Arc::new(AgentScopePolicy {
        pending_scope: false,
        relay_scope: ToolScopeEvaluation::NoMatch,
        classified_call: call.clone(),
        rewrite: false,
    });
    let table = BackendTable::new(
        [(ToolKey::new(&call.server, &call.tool), backend)],
        Some(policy),
    )
    .expect("isolated Memory backend table");
    let entry = CallEntry::new(
        Arc::new(NativeTools::new(
            memory_registry(Arc::clone(memory)),
            table,
            Arc::new(Verified(failing_pool())),
        )),
        Arc::new(CancelRegistry::new()),
        upstream,
    );
    let inbound = admitted(&agent_bearer());
    entry
        .call(EntryCall {
            inbound: &inbound,
            scope: None,
            call_id: None,
            session_ref: SESSION,
            project: Some(PROJECT),
            call,
        })
        .await
        .expect("gateway response")
}

async fn stored_memory(hub: &Hub, memory_id: &Value) -> Option<Value> {
    let memory_id = memory_id
        .as_str()
        .expect("recorded memory ID")
        .parse::<Uuid>()
        .expect("recorded memory UUID");
    hub.client
        .query_opt(
            "SELECT to_jsonb(memories) FROM memories WHERE id = $1",
            &[&memory_id],
        )
        .await
        .expect("read isolated memory row")
        .map(|row| row.get(0))
}

#[tokio::test]
async fn native_memory_gateway_replays_seven_recorded_write_tools() {
    let hub = Hub::open().await.expect("isolated test hub");
    let (memory, pool) = memory_gateway_store(&hub).await;
    let (user, machine) = (Uuid::new_v4(), Uuid::new_v4());
    let session = SESSION.parse::<Uuid>().expect("fixture session UUID");
    let project = PROJECT.parse::<Uuid>().expect("fixture project UUID");
    pool.transaction(None, async |tx| -> anyhow::Result<()> {
        tx.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'memory-gateway@example.test', 'Fixture', 'fixture')",
            &[&user],
        )
        .await?;
        tx.execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'memory-gateway', $2)",
            &[&machine, &user],
        )
        .await?;
        tx.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ($1, 'memory-gateway', $2, $3, $4)",
            &[
                &session,
                &machine,
                &SessionSource::Claude.as_str(),
                &project,
            ],
        )
        .await?;
        Ok(())
    })
    .await
    .expect("seed the admitted session for create provenance");
    // Create runs before importing the rows needed by the later recordings.
    for (recording, seed) in [
        (memory_recording!("create_memory_blank_rationale"), None),
        (memory_recording!("create_memory_ok"), None),
        (
            memory_recording!("update_memory_ok"),
            Some((
                memory_seed!("update_memory_ok"),
                "022fb328-aa03-5dcd-87e3-92ad7b370828",
            )),
        ),
        (
            memory_recording!("delete_memory_ok"),
            Some((
                memory_seed!("delete_memory_ok"),
                "08f89d2a-9e0c-59af-bce7-adb8cf04f2e0",
            )),
        ),
        (
            memory_recording!("restore_memory_ok"),
            Some((
                memory_seed!("restore_memory_ok"),
                "0f63619c-858f-5ad3-b6ae-363bf6a625ae",
            )),
        ),
        (
            memory_recording!("promote_memory_to_global_ok"),
            Some((
                memory_seed!("promote_memory_to_global_ok"),
                "d65aec4a-09d8-5958-840d-e134805650e9",
            )),
        ),
        (
            memory_recording!("demote_memory_from_global_ok"),
            Some((
                memory_seed!("demote_memory_from_global_ok"),
                "6a04c00a-e9d6-5916-889b-d9fad00351e6",
            )),
        ),
        (memory_recording!("move_memory_absent"), None),
    ] {
        if let Some((seed, recorded_project)) = seed {
            hub.client
                .batch_execute(&seed.replace(recorded_project, PROJECT))
                .await
                .expect("seed a recorded Memory row under the admitted project");
        }
        let (call, expected) = recorded_memory_call(recording);
        let actual = call_memory_entry(
            &memory,
            call.clone(),
            Backend::Native,
            Arc::new(UnusedUpstream),
        )
        .await;
        let tool = call.tool.as_str();
        if expected["success"] == false {
            assert_eq!(actual, expected, "{tool}");
            continue;
        }
        if let Some(recorded) = expected["result"].get("memory") {
            let row = &actual["memory"];
            for field in [
                "is_global",
                "rationale",
                "source_task_id",
                "created_by_agent",
            ] {
                if let Some(value) = recorded.get(field) {
                    assert_eq!(row.get(field), Some(value), "{tool}: {field}");
                }
            }
            assert_eq!(row["project_id"], PROJECT, "{tool}: admitted owner");
            if tool != "create_memory" {
                assert_eq!(row["id"], recorded["id"], "{tool}: Memory ID");
            }
        } else {
            assert_eq!(actual, expected["result"], "{tool}");
        }
        let id = call
            .arguments
            .get("memory_id")
            .unwrap_or(&actual["memory"]["id"]);
        let row = stored_memory(&hub, id).await;
        match tool {
            "create_memory" => {
                assert_eq!(
                    actual["similar_existing"],
                    expected["result"]["similar_existing"]
                );
                let row = row.expect("created row");
                assert_eq!(row["source_session_id"], SESSION);
                assert_eq!(row["content"], call.arguments["content"]);
            }
            "update_memory" => assert_eq!(row.expect("updated row")["tags"], json!(["synthetic"])),
            "delete_memory" => assert!(row.is_none()),
            "restore_memory" => assert_eq!(row.expect("restored row")["deleted_at"], Value::Null),
            "promote_memory_to_global" => assert_eq!(row.expect("promoted row")["is_global"], true),
            "demote_memory_from_global" => {
                assert_eq!(row.expect("demoted row")["is_global"], false)
            }
            _ => unreachable!("the other recorded operations return a domain refusal"),
        }
    }
}

struct RecordedMemoryUpstream {
    calls: Mutex<Vec<CanonicalCall>>,
    result: Value,
}

impl Upstream for RecordedMemoryUpstream {
    fn send<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        self.calls
            .lock()
            .expect("upstream calls")
            .push(call.clone());
        Box::pin(async { self.result.clone() })
    }
}

#[tokio::test]
async fn a_proxy_memory_write_uses_the_upstream_once_without_a_native_effect() {
    let hub = Hub::open().await.expect("isolated test hub");
    let (memory, _) = memory_gateway_store(&hub).await;
    let (call, expected) = recorded_memory_call(memory_recording!("delete_memory_ok"));
    hub.client
        .batch_execute(
            &memory_seed!("delete_memory_ok")
                .replace("08f89d2a-9e0c-59af-bce7-adb8cf04f2e0", PROJECT),
        )
        .await
        .expect("seed a live caller-owned Memory row");
    let id = &call.arguments["memory_id"];
    let before = stored_memory(&hub, id).await.expect("seeded row");
    let upstream = Arc::new(RecordedMemoryUpstream {
        calls: Mutex::new(Vec::new()),
        result: expected.clone(),
    });
    let actual = call_memory_entry(&memory, call.clone(), Backend::Proxy, upstream.clone()).await;
    assert_eq!(actual, expected);
    assert_eq!(
        upstream.calls.lock().expect("upstream calls").as_slice(),
        std::slice::from_ref(&call)
    );
    assert_eq!(stored_memory(&hub, id).await, Some(before));
}

#[tokio::test]
async fn a_required_memory_write_refuses_when_scope_was_not_evaluated() {
    let inbound = admitted(&agent_bearer());
    let scope = scope_for(&inbound, &failing_pool()).await;
    let context =
        CallContext::new(SESSION, Some(PROJECT.into())).with_authority(scope.authority().clone());
    let call = CanonicalCall {
        server: "gobby-memory".into(),
        tool: "update_memory".into(),
        arguments: Map::from_iter([
            ("memory_id".into(), json!(Uuid::from_u128(801))),
            ("tags".into(), json!(["fixture"])),
        ]),
    };
    let policy = AgentScopePolicy {
        pending_scope: false,
        relay_scope: ToolScopeEvaluation::NotEvaluated,
        classified_call: call.clone(),
        rewrite: false,
    };
    assert!(matches!(
        bind_native_dispatch(&inbound, &context, &call, Some(&policy)).await,
        Err(PolicyError::Refused)
    ));
    assert_eq!(
        policy.before(&context, &call).await,
        Ok(PolicyOutcome::Allow)
    );
    assert!(matches!(
        bind_native_dispatch(&inbound, &context, &call, Some(&policy)).await,
        Err(PolicyError::Refused)
    ));
    context
        .policy_not_after
        .set(tokio::time::Instant::now() + policy.deadline())
        .expect("set deadline once");

    let result = bind_native_dispatch(&inbound, &context, &call, Some(&policy)).await;
    assert_eq!(
        result.map(|bound| bound.is_some()),
        Err(PolicyError::Refused),
        "an allowed native Memory write still needs a scope evaluation"
    );
    let pending = AgentScopePolicy {
        pending_scope: true,
        ..policy
    };
    assert!(matches!(
        bind_native_dispatch(&inbound, &context, &call, Some(&pending)).await,
        Err(PolicyError::Unavailable)
    ));
}

#[tokio::test]
async fn a_rewritten_memory_write_requires_its_own_scope() {
    let caller = agent_bearer();
    let inbound = admitted(&caller);
    let scope = scope_for(&inbound, &failing_pool()).await;
    let call_context =
        CallContext::new(SESSION, Some(PROJECT.into())).with_authority(scope.authority().clone());
    let original = carrier_call("relay");
    let canonical = CanonicalCall {
        server: "gobby-memory".into(),
        tool: "update_memory".into(),
        arguments: Map::from_iter([("tags".into(), json!(["fixture"]))]),
    };
    let policy = Arc::new(AgentScopePolicy {
        pending_scope: false,
        relay_scope: ToolScopeEvaluation::NoMatch,
        classified_call: canonical.clone(),
        rewrite: true,
    });
    let table = BackendTable::new(
        [(
            ToolKey::new(&canonical.server, &canonical.tool),
            Backend::Native,
        )],
        Some(policy.clone()),
    )
    .expect("the isolated Memory route");
    let original = CanonicalCall {
        arguments: Map::new(),
        ..original
    };
    let rewritten =
        intercept::policy_pass(&table, policy.as_ref(), &call_context, original.clone())
            .await
            .expect("policy rewrites to the native Memory route");
    assert_eq!(rewritten, canonical);
    assert!(matches!(
        bind_native_dispatch(&inbound, &call_context, &rewritten, None).await,
        Err(PolicyError::Refused)
    ));

    let bound = bind_native_dispatch(&inbound, &call_context, &rewritten, Some(policy.as_ref()))
        .await
        .expect("evaluate the rewritten call")
        .expect("bind the rewritten call");
    let context = ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(expected_caller(&caller)),
        dispatch_authority: Some(bound.authority().clone()),
        ..ToolContext::default()
    };
    assert!(matches!(
        memory_write_policy(&context, &rewritten),
        Ok(gobby_memory::MemoryWritePolicy::Compiled)
    ));
    assert!(matches!(
        memory_write_policy(&context, &original),
        Err(PolicyError::Refused)
    ));

    let tools = Arc::new(NativeTools::new(
        ToolRegistry::new(vec![]).expect("empty fixture registry"),
        table,
        Arc::new(Verified(failing_pool())),
    ));
    let try_nested = || {
        dispatch(
            Some(Arc::clone(&tools)),
            None,
            (&rewritten.server, &rewritten.tool),
            rewritten.arguments.clone(),
            context
                .dispatch_authority
                .as_ref()
                .expect("fixture receipt"),
        )
    };
    assert!(matches!(
        try_nested().await,
        Err(InProcessDispatchError::Unauthorized)
    ));
    drop(bound);
    assert!(matches!(
        memory_write_policy(&context, &rewritten),
        Err(PolicyError::Refused)
    ));
    assert!(matches!(
        try_nested().await,
        Err(InProcessDispatchError::Unauthorized)
    ));
}

#[tokio::test]
async fn visible_global_decisions_do_not_authorize_inapplicable_operations() {
    for (server, tool) in [
        ("gobby-memory", "create_memory"),
        ("gobby-memory", "restore_memory"),
        ("gobby-memory", "move_memory"),
        (CARRIER, "update_memory"),
    ] {
        let call = CanonicalCall {
            server: server.into(),
            tool: tool.into(),
            arguments: Map::new(),
        };
        if server == "gobby-memory" {
            assert!(
                matches!(
                    bind_visible_global_fixture(&call).await,
                    Err(PolicyError::Refused)
                ),
                "{server}:{tool}"
            );
        } else {
            let (_bound, context) = bind_visible_global_fixture(&call)
                .await
                .expect("bind unrelated call");
            assert!(matches!(
                memory_write_policy(&context, &call),
                Err(PolicyError::Refused)
            ));
        }
    }
}

async fn bind_visible_global_fixture(
    call: &CanonicalCall,
) -> Result<(BoundDispatch, ToolContext), PolicyError> {
    let caller = agent_bearer();
    let inbound = admitted(&caller);
    let scope = scope_for(&inbound, &failing_pool()).await;
    let call_context =
        CallContext::new(SESSION, Some(PROJECT.into())).with_authority(scope.authority().clone());
    call_context
        .authorized_scope
        .set(scope)
        .expect("set scope once");
    let policy = AgentScopePolicy {
        pending_scope: false,
        relay_scope: ToolScopeEvaluation::Decision(ToolScope::VisibleGlobal),
        classified_call: call.clone(),
        rewrite: false,
    };
    call_context
        .policy_not_after
        .set(tokio::time::Instant::now() + policy.deadline())
        .expect("set deadline once");
    let bound = bind_native_dispatch(&inbound, &call_context, call, Some(&policy))
        .await?
        .expect("bind verified caller");
    let tool_context = ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(expected_caller(&caller)),
        dispatch_authority: Some(bound.authority().clone()),
        ..ToolContext::default()
    };
    Ok((bound, tool_context))
}

#[tokio::test]
async fn the_memory_write_adapter_applies_the_bound_call_to_the_memory_family() {
    let hub = Hub::open().await.expect("isolated test hub");
    let project = PROJECT.parse::<Uuid>().expect("fixture project UUID");
    let id = Uuid::new_v4();
    hub.client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'memory-adapter')",
            &[&project],
        )
        .await
        .expect("caller project");
    hub.client
        .execute(
            "INSERT INTO memories (id, project_id, content) VALUES ($1, $2, 'Fixture memory')",
            &[&id, &project],
        )
        .await
        .expect("caller-owned memory");
    let pool = Arc::new(hub_pool(hub.url()));
    let memory = gobby_memory::MemoryFamily::record_fixture();
    let family_context = context(Extensions::new(), None, Some(Arc::clone(&pool)));
    gobby_core::route_family::RouteFamily::<()>::start(&memory, &family_context)
        .await
        .expect("start isolated Memory fixture");

    let caller = agent_bearer();
    let inbound = admitted(&caller);
    let scope = scope_for(&inbound, &pool).await;
    let call_context =
        CallContext::new(SESSION, Some(PROJECT.into())).with_authority(scope.authority().clone());
    call_context
        .authorized_scope
        .set(scope)
        .expect("set scope once");
    call_context
        .policy_not_after
        .set(tokio::time::Instant::now() + Duration::from_secs(2))
        .expect("set deadline once");
    let call = CanonicalCall {
        server: "gobby-memory".into(),
        tool: "delete_memory".into(),
        arguments: Map::from_iter([("memory_id".into(), json!(id))]),
    };
    let policy = AgentScopePolicy {
        pending_scope: false,
        relay_scope: ToolScopeEvaluation::Decision(ToolScope::Restrict),
        classified_call: call.clone(),
        rewrite: false,
    };
    let bound = bind_native_dispatch(&inbound, &call_context, &call, Some(&policy))
        .await
        .expect("evaluate exact call")
        .expect("bind verified caller");
    let tool_context = ToolContext {
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        caller: Some(expected_caller(&caller)),
        dispatch_authority: Some(bound.authority().clone()),
        ..ToolContext::default()
    };
    assert_eq!(
        dispatch_memory_write(&memory, &tool_context, &call).await,
        Ok(Some(json!({"success": true})))
    );
    assert!(
        hub.client
            .query_opt("SELECT id FROM memories WHERE id = $1", &[&id])
            .await
            .expect("look up fixture memory")
            .is_none()
    );
}

#[tokio::test]
async fn an_expired_tool_scope_evaluation_refuses_the_dispatch() {
    let gateway = Gateway::with_policy(Arc::new(AgentScopePolicy {
        pending_scope: true,
        relay_scope: ToolScopeEvaluation::NotEvaluated,
        classified_call: carrier_call("relay"),
        rewrite: false,
    }))
    .await;
    assert_eq!(
        call_agent_tool(&gateway, "echo").await,
        Some(crate::mcp::call_tool::failure(
            "policy evaluation unavailable"
        ))
    );
    assert!(gateway.probe.handled().is_empty());
}

#[tokio::test]
async fn the_mcp_handler_gets_a_live_receipt_of_its_call_that_ends_with_the_answer() {
    let gateway = Gateway::new().await;
    let answer = Gateway::call(Arc::clone(&gateway.runtime), "relay", json!({})).await;
    assert!(answer.contains("relayed"), "the relay answered: {answer}");
    assert_eq!(
        gateway.probe.handled(),
        [handled("relay"), handled("echo")],
        "the handler and its nested call see the verified caller and the authorized scope"
    );
    assert_eq!(gateway.probe.nested(), [Ok(json!({"echo": true}))]);

    let carrier = gateway.probe.carrier(0);
    assert_eq!(
        echo(&gateway.probe.slot, &carrier).await,
        Err(InProcessDispatchError::Unauthorized),
        "the carrier stops authorizing once its call is answered"
    );
    assert_eq!(
        gateway.probe.handled().len(),
        2,
        "nothing ran after the answer"
    );
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_handler_keeps_its_receipt_until_its_task_ends() {
    let gateway = Gateway::new().await;
    let mut answering = tokio::spawn(Gateway::call(
        Arc::clone(&gateway.runtime),
        wait_tool(),
        json!({"timeout": 900}),
    ));
    handler_started(&gateway.probe, &mut answering).await;
    let answer = tokio::time::timeout(Duration::from_secs(2 * 3600), answering)
        .await
        .expect("the wrapper answers within its limit")
        .expect("the call answers");
    assert!(
        answer.contains("mcp_wrapper_timeout"),
        "the wrapper timed the call out: {answer}"
    );

    let carrier = gateway.probe.carrier(0);
    assert_eq!(
        echo(&gateway.probe.slot, &carrier).await,
        Ok(json!({"echo": true})),
        "the timed-out handler still runs, so its carrier still authorizes"
    );
    gateway.probe.release.notify_one();
    released(&carrier).await;
    assert_eq!(
        gateway.probe.nested(),
        [Ok(json!({"echo": true}))],
        "the released handler's own nested call ran under its receipt"
    );
    assert_eq!(
        echo(&gateway.probe.slot, &carrier).await,
        Err(InProcessDispatchError::Unauthorized),
        "the carrier ends with the handler's task"
    );
    assert_eq!(
        gateway.probe.handled(),
        [handled("wait"), handled("echo"), handled("echo")]
    );
}

#[tokio::test]
async fn the_shared_dispatcher_reads_the_bags_filled_slot() {
    let gateway = Gateway::new().await;
    let dispatcher = shared_dispatch(&gateway.ctx).expect("the bag holds the slot");
    let parts = admitted(&api_key());
    let authority = EffectAuthority::from_verified(&parts, &failing_pool())
        .await
        .expect("a verified API key");
    let scope = AuthorizedScope::new(
        authority,
        Some(OTHER_SESSION.into()),
        Some(PROJECT.into()),
        Some(DISPATCH_PROJECT.into()),
    );
    let bound = bind_verified_dispatch(&parts, &scope).expect("a verified API key mints");
    assert_eq!(
        echo(&*dispatcher, bound.authority()).await,
        Ok(json!({"echo": true}))
    );
    assert_eq!(gateway.probe.handled(), [handled("echo")]);
    assert!(
        shared_dispatch(&context(Extensions::new(), None, None)).is_none(),
        "a composition with no slot has no dispatcher"
    );
}

#[tokio::test]
async fn an_ended_invocation_refuses_new_calls_while_an_earlier_one_is_in_flight() {
    let gateway = Gateway::new().await;
    let bound = bind_daemon_owned(daemon_owned_scope()).expect("a daemon-owned receipt");
    let carrier = bound.authority().clone();
    let mut parked = tokio::spawn({
        let (slot, carrier) = (gateway.probe.slot.clone(), carrier.clone());
        async move { slot.call(CARRIER, wait_tool(), Map::new(), &carrier).await }
    });
    handler_started(&gateway.probe, &mut parked).await;
    drop(bound);
    assert_eq!(
        echo(&gateway.probe.slot, &carrier).await,
        Err(InProcessDispatchError::Unauthorized),
        "the invocation's end refuses a new call, though the parked call is still in flight"
    );
    gateway.probe.release.notify_one();
    assert_eq!(
        parked.await.expect("the parked call joins"),
        Ok(json!({"released": null})),
        "the call admitted before the end finishes"
    );
    assert_eq!(
        gateway.probe.nested(),
        [Err(InProcessDispatchError::Unauthorized)],
        "the parked handler's own nested call after the end is refused"
    );
}

/// A nested in-process call naming an alias of a Native tool's server is dispatched
/// natively under the alias's target, as Python's in-process `call_tool` aliases. A call
/// naming the proxy namespace goes to the Proxy backend as given, though one Native server
/// owns the tool, so Python's owner lookup decides it (coordinator ruling 7932fd04); this
/// fixture binds no Proxy backend, so that leg is unavailable and nothing runs natively.
#[tokio::test]
async fn a_nested_call_naming_an_alias_dispatches_the_target_and_the_namespace_goes_to_the_proxy() {
    let gateway = Gateway::new().await;
    let mut answering = tokio::spawn(Gateway::call(
        Arc::clone(&gateway.runtime),
        wait_tool(),
        json!({"timeout": 900}),
    ));
    handler_started(&gateway.probe, &mut answering).await;
    let carrier = gateway.probe.carrier(0);
    let mut observed = Vec::new();
    for server in [CARRIER_ALIAS, PROXY_NAMESPACE] {
        let answer = gateway
            .probe
            .slot
            .call(server, "echo", Map::new(), &carrier)
            .await;
        observed.push((server, answer));
    }
    gateway.probe.release.notify_one();
    answering.await.expect("the call answers");
    assert_eq!(
        (observed, gateway.probe.handled()),
        (
            vec![
                (CARRIER_ALIAS, Ok(json!({"echo": true}))),
                (
                    PROXY_NAMESPACE,
                    Err(InProcessDispatchError::SeamUnavailable)
                ),
            ],
            vec![handled("wait"), handled("echo"), handled("echo")],
        )
    );
}

/// A nested call naming an alias is routed by the alias's target alone, as Python replaces
/// the alias first: a Native entry keyed by the alias itself, for a tool the target does
/// not hold, is never dispatched, and the call goes to the Proxy backend, which this
/// fixture leaves unbound, so nothing runs natively.
#[tokio::test]
async fn a_nested_call_naming_an_alias_never_dispatches_an_entry_keyed_by_the_alias() {
    let gateway = Gateway::with_entries(
        Arc::new(Scoping),
        None,
        vec![(ToolKey::new(CARRIER_ALIAS, "shadowed"), Backend::Native)],
    )
    .await;
    let mut answering = tokio::spawn(Gateway::call(
        Arc::clone(&gateway.runtime),
        wait_tool(),
        json!({"timeout": 900}),
    ));
    handler_started(&gateway.probe, &mut answering).await;
    let carrier = gateway.probe.carrier(0);
    let answer = gateway
        .probe
        .slot
        .call(CARRIER_ALIAS, "shadowed", Map::new(), &carrier)
        .await;
    gateway.probe.release.notify_one();
    answering.await.expect("the call answers");
    assert_eq!(
        (answer, gateway.probe.handled()),
        (
            Err(InProcessDispatchError::SeamUnavailable),
            vec![handled("wait"), handled("echo")],
        )
    );
}
