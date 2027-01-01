//! Native `/mcp` interception through the real front door.
//!
//! Only a request meeting every interception condition is served natively: an API key or
//! class A cookie, a POST in a handshake era, an Open session entry owned by the request's
//! credential, a body passing every SDK check that ends in one `tools/call` of `call_tool`,
//! a Native inner tool with a resolved caller session, and a passing liveness probe. A
//! request failing any of them is relayed whole and Python answers it. A served call runs
//! the policy pass once, dispatches only on its outcome, and answers in Python's `/mcp`
//! shapes: the wrapper refusals, the wait cap, failure flattening and the stripped success
//! field.
//!
//! Every door here starts its gateway state through the native runtime start: the context
//! the runtime is started over holds the fake internal caller, the effect barrier and the
//! fixture's native tools, and the host policy and the session table come only from it.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::api_key_format;
use gobby_core::family::{
    BackendStatus, ConfigEpoch, Extensions as ContextExtensions, FamilyContext,
};
use gobby_core::mcp::{
    ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::cookie::{
    BROWSER_COOKIE_PREFIX, SessionCookieVerifier, token_hash,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::cors::CorsPolicy;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::cancel::{Refused, Scope};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PostDispatch, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::resolve::{AliasTable, PROXY_NAMESPACE};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::session::{
    DeleteAnswer, EffectBarrier, OwnerKey, SessionTable, Ticket, session_not_found,
};
use gobby_daemon::mcp::surface::{GatewayMount, McpTransport};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

use crate::common::fixture_args::fixture_args;
use crate::mcp_mount::{CLASS_A_USER, class_a_database};
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// The MCP session every fixture entry is held under.
pub(crate) const SESSION: &str = "fixture-session-1";

/// The caller session reference every served call names, and what it resolves to.
pub(crate) const CALLER_REF: &str = "#7";
pub(crate) const CALLER_SESSION: &str = "4b000000-0000-4000-8000-0000000000aa";
pub(crate) const CALLER_PROJECT: &str = "4b000000-0000-4000-8000-0000000000bb";

const PROTOCOL: &str = "2025-06-18";
const ORIGIN: &str = "http://localhost:5173";
const HOST: &str = "127.0.0.1:60887";
const PEER: &str = "127.0.0.1:4000";
const BREAK_GLASS: &str = "fixture-break-glass-credential";

/// The synthetic server every fixture tool is registered on.
const SERVER: &str = "fixture-gw";
/// A synthetic alias of [`SERVER`] in the fixture's alias table.
const SERVER_ALIAS: &str = "fixture-gw-alias";
const SESSIONS_SERVER: &str = "gobby-sessions";
const STATUS_LINE_TOOL: &str = "set_status_line";
const SESSION_TOOLS: &[&str] = &[
    "register_session",
    "set_handoff",
    "get_handoff",
    "hold_session_claims",
    "release_session_claims_hold",
    "release_composer",
    "mark_loop_complete",
    STATUS_LINE_TOOL,
    "feedback",
];

/// The wait tools and the wrapper's timeouts, from the wrapper contract gmcp shares with
/// Python.
const WRAPPER_CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gmcp/contracts/mcp_wrapper.v1.json"
));

/// The first wait tool the wrapper contract names.
fn wait_tool() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let contract: Value = serde_json::from_str(WRAPPER_CONTRACT).expect("the wrapper contract");
        contract["wait_tool_names"][0]
            .as_str()
            .expect("a wait tool name")
            .to_owned()
    })
}

// The fixture's native tools.

/// One native dispatch, as the tool saw it.
#[derive(Clone, Debug, PartialEq)]
struct Dispatched {
    tool: String,
    arguments: Value,
    session: Option<String>,
    project: Option<String>,
}

pub(crate) type Shared<T> = Arc<Mutex<T>>;

pub(crate) fn take<T>(shared: &Shared<Vec<T>>) -> Vec<T> {
    std::mem::take(&mut *shared.lock().expect("a fixture log"))
}

/// The fixture family: tools with fixed answers, each recording what it was dispatched
/// with.
struct FixtureFamily {
    dispatched: Shared<Vec<Dispatched>>,
    /// Lets one stalled tool answer.
    release: Arc<Notify>,
}

struct FixtureSessionsTool(FixtureFamily);

impl ToolFamily for FixtureSessionsTool {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            SESSIONS_SERVER,
            "Fixture Sessions server",
            SESSION_TOOLS
                .iter()
                .map(|&tool| {
                    self.0
                        .tool_taking::<SessionArgs, _>(tool, |_| Some(Ok(echo_result())))
                })
                .collect(),
        )
    }
}

/// The result `native_echo` answers.
fn echo_result() -> Value {
    json!({"success": true, "text": "caf\u{e9}", "seconds": 300.0, "n": 2})
}

fixture_args!(FixtureArgs {
    "a", "b", "c", "n", "error", "hint", "marker", "message", "other", "panic", "stall", "timeout",
    "timeout_seconds",
});

// The keys the sessions tests send to the fixture sessions tools.
fixture_args!(SessionArgs {
    "current_state", "external_id", "failed_attempt_id", "next_steps", "observations",
    "project_id", "reason", "reconcile_late_compact", "session_id", "status_line",
});

/// A fixture tool's raw arguments, whichever key set its schema publishes.
trait RawArguments: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static {
    fn into_value(self) -> Value;
}

impl RawArguments for FixtureArgs {
    fn into_value(self) -> Value {
        self.0
    }
}

impl RawArguments for SessionArgs {
    fn into_value(self) -> Value {
        self.0
    }
}

impl FixtureFamily {
    fn tool<F>(&self, name: &'static str, answer: F) -> ToolDefinition
    where
        F: Fn(&Value) -> Option<Result<Value, ToolError>> + Send + Sync + 'static,
    {
        self.tool_taking::<FixtureArgs, F>(name, answer)
    }

    /// [`FixtureFamily::tool`] with the schema of the raw arguments `A`.
    fn tool_taking<A, F>(&self, name: &'static str, answer: F) -> ToolDefinition
    where
        A: RawArguments,
        F: Fn(&Value) -> Option<Result<Value, ToolError>> + Send + Sync + 'static,
    {
        let dispatched = Arc::clone(&self.dispatched);
        let release = Arc::clone(&self.release);
        let answer = Arc::new(answer);
        ToolDefinition::new(
            name,
            "Fixture tool",
            move |ctx: ToolContext, arguments: A| {
                let arguments = arguments.into_value();
                dispatched.lock().expect("dispatches").push(Dispatched {
                    tool: name.to_owned(),
                    arguments: arguments.clone(),
                    session: ctx.session_id.clone(),
                    project: ctx.project_id.clone(),
                });
                let answer = Arc::clone(&answer);
                let release = Arc::clone(&release);
                async move {
                    match answer(&arguments) {
                        Some(result) => result,
                        None => {
                            release.notified().await;
                            Ok(json!({"success": true, "released": true}))
                        }
                    }
                }
            },
        )
    }
}

impl ToolFamily for FixtureFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            SERVER,
            "Fixture gateway server",
            vec![
                self.tool("native_echo", |_| Some(Ok(echo_result()))),
                self.tool("marked_echo", |_| Some(Ok(echo_result())))
                    .relay_with("marker"),
                self.tool("native_refused", |_| {
                    Some(Ok(json!({
                        "success": false,
                        "error": "bad input",
                        "hint": "try again",
                        "schema": {"type": "object", "description": "caf\u{e9}", "default": 300.0}
                    })))
                }),
                self.tool("native_float_failure", |_| {
                    Some(Ok(json!({
                        "success": false,
                        "error": 1e20,
                        "hint": 1e-7,
                        "schema": {"examples": [1e20, 1e-7], "description": "café"}
                    })))
                }),
                // Fails with the `error` and `hint` it was called with.
                self.tool("native_echoed_failure", |arguments| {
                    Some(Ok(json!({
                        "success": false,
                        "error": arguments.get("error").cloned().unwrap_or(Value::Null),
                        "hint": arguments.get("hint").cloned().unwrap_or(Value::Null),
                    })))
                }),
                // Panics with the `message` argument, or a fixed message without one.
                self.tool("native_panic", |arguments| {
                    let message = arguments.get("message").and_then(Value::as_str);
                    panic!("{}", message.unwrap_or("fixture raises"))
                }),
                self.tool("native_failing", |arguments| {
                    let code = if arguments.get("marker").and_then(Value::as_str)
                        == Some("ambiguous-dispatch")
                    {
                        "DISPATCH_UNKNOWN"
                    } else {
                        "FIXTURE_FAILED"
                    };
                    Some(Err(ToolError::Failed {
                        code: code.into(),
                        message: "fixture failure".into(),
                    }))
                }),
                self.tool("rewrite_target", |_| {
                    Some(Ok(json!({"success": true, "rewritten": true})))
                }),
                self.tool("proxy_tool", |_| Some(Ok(json!({"success": true})))),
                self.tool("compare_tool", |_| Some(Ok(json!({"success": true})))),
                // Answers only once released.
                self.tool("native_stall", |_| None),
                // A wait tool that answers, or only once released when asked to stall.
                self.tool(wait_tool(), |arguments| {
                    assert!(
                        arguments.get("panic") != Some(&Value::Bool(true)),
                        "fixture raises"
                    );
                    (arguments.get("stall") != Some(&Value::Bool(true)))
                        .then(|| Ok(json!({"success": true, "output": "done"})))
                }),
            ],
        )
    }
}

fn backend_of(tool: &str) -> Backend {
    match tool {
        "proxy_tool" => Backend::Proxy,
        "compare_tool" => Backend::Compare,
        _ => Backend::Native,
    }
}

/// What the fixture policy decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decide {
    Allow,
    Deny,
    RewriteToNative,
    RewriteToProxy,
    Refuse,
    Fail,
    Stall,
}

/// A policy that answers its scripted decision and records every pass.
struct FixturePolicy {
    decide: Mutex<Decide>,
    passes: Shared<Vec<(CallContext, CanonicalCall)>>,
}

/// How long the gateway waits for the fixture policy.
const POLICY_DEADLINE: Duration = Duration::from_millis(200);

impl PreDispatch for FixturePolicy {
    fn deadline(&self) -> Duration {
        POLICY_DEADLINE
    }

    fn before<'a>(
        &'a self,
        ctx: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            self.passes
                .lock()
                .expect("policy passes")
                .push((ctx.clone(), call.clone()));
            let decide = *self.decide.lock().expect("a decision");
            let arguments = |value: Value| match value {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            match decide {
                Decide::Allow => Ok(PolicyOutcome::Allow),
                Decide::Deny => Ok(PolicyOutcome::Deny(json!({
                    "success": false,
                    "error": "denied by the fixture policy",
                    "error_code": "TOOL_BLOCKED",
                    "server_name": call.server,
                    "tool_name": call.tool,
                }))),
                Decide::RewriteToNative => Ok(PolicyOutcome::Rewrite {
                    server: SERVER.into(),
                    tool: "rewrite_target".into(),
                    arguments: arguments(json!({"b": 3, "c": 4})),
                }),
                Decide::RewriteToProxy => Ok(PolicyOutcome::Rewrite {
                    server: SERVER.into(),
                    tool: "proxy_tool".into(),
                    arguments: Map::new(),
                }),
                Decide::Refuse => Err(PolicyError::Refused),
                Decide::Fail => Err(PolicyError::Unavailable),
                Decide::Stall => std::future::pending().await,
            }
        })
    }
}

/// Resolves [`CALLER_REF`] and [`CALLER_SESSION`] to the fixture caller, in its own project
/// or the one the call names; any other reference resolves to nothing.
pub(crate) struct FixtureSessions;

impl CallerSessions for FixtureSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let known = reference == CALLER_REF || reference == CALLER_SESSION;
            (known && project.is_none_or(|project| project == CALLER_PROJECT))
                .then(|| CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into())))
        })
    }
}

/// A post-dispatch hook that records the tool and the result of every call it sees.
struct FixtureHook {
    seen: Shared<Vec<String>>,
    results: Shared<Vec<Value>>,
}

impl PostDispatch for FixtureHook {
    fn after<'a>(
        &'a self,
        _ctx: &'a CallContext,
        call: &'a CanonicalCall,
        result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.seen
                .lock()
                .expect("hook calls")
                .push(call.tool.clone());
            self.results
                .lock()
                .expect("hook results")
                .push(result.clone());
        })
    }
}

// The probe and the relay target.

/// How the fake internal caller answers a probe's `ping`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ping {
    Result,
    NotFound,
    Error,
    /// A JSON-RPC error inside a 200, as an SSE event.
    ErrorSse,
    /// The correlated response carrying an error member beside its result, as JSON.
    ResultAndError,
    /// The correlated response carrying an error member beside its result, as an SSE event.
    ResultAndErrorSse,
}

/// An in-memory internal caller that answers every probe with its scripted [`Ping`] and
/// counts the probes.
struct FakeInternal {
    ping: Mutex<Ping>,
    probes: Mutex<usize>,
}

pub(crate) fn json_response(status: u16, body: &Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("a response")
}

/// A 200 carrying `message` as one SSE event.
fn event_response(message: &Value) -> Response<Body> {
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(Body::from(format!(
            "event: message\r\ndata: {message}\r\n\r\n"
        )))
        .expect("a response")
}

impl InternalCall for FakeInternal {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            *self.probes.lock().expect("probes") += 1;
            let bytes = outbound
                .body
                .collect()
                .await
                .map(|body| body.to_bytes())
                .unwrap_or_default();
            let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            let ping = *self.ping.lock().expect("ping");
            Ok(match ping {
                Ping::Result => {
                    json_response(200, &json!({"jsonrpc": "2.0", "id": id, "result": {}}))
                }
                Ping::NotFound => json_response(
                    404,
                    &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Session not found"}}),
                ),
                Ping::Error => json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "boom"}}),
                ),
                Ping::ErrorSse => event_response(
                    &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "boom"}}),
                ),
                Ping::ResultAndError => json_response(
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "result": {}, "error": {"code": -32603, "message": "boom"}}),
                ),
                Ping::ResultAndErrorSse => event_response(
                    &json!({"jsonrpc": "2.0", "id": id, "result": {}, "error": {"code": -32603, "message": "boom"}}),
                ),
            })
        })
    }
}

/// Runs an armed action once, in the gap between probe and commit.
#[derive(Default)]
pub(crate) struct Gap {
    action: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Gap {
    pub(crate) fn arm(&self, action: impl FnOnce() + Send + 'static) {
        *self.action.lock().expect("gap") = Some(Box::new(action));
    }
}

impl EffectBarrier for Gap {
    fn between<'a>(&'a self, _ticket: &'a Ticket) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let action = self.action.lock().expect("gap").take();
            if let Some(action) = action {
                action();
            }
        })
    }
}

/// The body the stub backend answers a relayed request with: Python's stand-in. A POST
/// carrying a JSON-RPC id gets a result naming that id as an SSE event, any other POST and
/// every GET or DELETE an empty body.
pub(crate) fn stub_body(method: &Method, body: &[u8]) -> String {
    if *method != Method::POST {
        return String::new();
    }
    let message: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match message.get("id") {
        Some(id) if !id.is_null() => {
            let reply = json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "relayed"}], "isError": false}});
            format!("event: message\r\ndata: {reply}\r\n\r\n")
        }
        _ => String::new(),
    }
}

/// One request the stub backend received.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Relayed {
    pub(crate) method: Method,
    pub(crate) target: String,
    pub(crate) body: Bytes,
}

/// A backend standing in for Python: it answers by [`stub_body`], a DELETE with its
/// scripted status, and records what it received.
pub(crate) async fn stub_backend(delete: Shared<u16>) -> (SocketAddr, Shared<Vec<Relayed>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let received: Shared<Vec<Relayed>> = Arc::default();
    let log = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let delete = Arc::clone(&delete);
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let delete = Arc::clone(&delete);
                    let log = Arc::clone(&log);
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        log.lock().expect("relayed").push(Relayed {
                            method: parts.method.clone(),
                            target: parts.uri.to_string(),
                            body: body.clone(),
                        });
                        let status = if parts.method == Method::DELETE {
                            *delete.lock().expect("delete status")
                        } else {
                            200
                        };
                        let text = stub_body(&parts.method, &body);
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(status)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(text)).boxed())
                                .expect("a reply"),
                        )
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, received)
}

// The doors.

/// Accepts any well-formed key and names one fixed key of `user-1`.
pub(crate) struct FixedKey(pub(crate) &'static str);

impl KeyResolver for FixedKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        let key_id = self.0;
        Box::pin(async move {
            Ok(Some(KeyIdentity {
                user_id: "user-1".into(),
                machine_id: "machine-1".into(),
                key_id: key_id.into(),
            }))
        })
    }
}

pub(crate) fn api_key_owner(key_id: &str) -> OwnerKey {
    OwnerKey::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: key_id.into(),
    }
}

pub(crate) fn auth(resolver: Arc<dyn KeyResolver>) -> Arc<AuthState> {
    Arc::new(
        AuthState::new("boot-secret".into(), Some(resolver), PathBuf::new()).expect("auth state"),
    )
}

/// What one fixture's doors share: one stub backend, one fake internal caller, one runtime.
struct Gateway {
    context: Arc<FamilyContext>,
    backend: SocketAddr,
    relayed: Shared<Vec<Relayed>>,
    delete: Shared<u16>,
    internal: Arc<FakeInternal>,
    gap: Arc<Gap>,
    status: Arc<watch::Sender<BackendStatus>>,
    policy: Arc<FixturePolicy>,
    passes: Shared<Vec<(CallContext, CanonicalCall)>>,
    dispatched: Shared<Vec<Dispatched>>,
    hooked: Shared<Vec<String>>,
    hook_results: Shared<Vec<Value>>,
    release: Arc<Notify>,
    home: tempfile::TempDir,
}

/// What a fixture observed for one request, beyond its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Effects {
    probes: usize,
    passes: usize,
    dispatched: usize,
    relayed: usize,
}

impl Gateway {
    async fn new() -> Self {
        Self::with_native(&[]).await
    }

    /// [`Gateway::new`] with each `server:tool` in `native` also compiled Native, whether or
    /// not the fixture registers it.
    async fn with_native(native: &[(&str, &str)]) -> Self {
        Self::with_transport(native, McpTransport::Proxy).await
    }

    async fn with_transport(native: &[(&str, &str)], transport: McpTransport) -> Self {
        let mut extensions = ContextExtensions::new();
        if transport == McpTransport::Native {
            extensions.insert(transport);
        }
        Self::with_context(native, None, ConfigEpoch::unpublished(), extensions).await
    }

    async fn with_context(
        native: &[(&str, &str)],
        pool: Option<Arc<gobby_core::postgres_pool::Pool>>,
        epoch: ConfigEpoch,
        mut extensions: ContextExtensions,
    ) -> Self {
        let delete = Arc::new(Mutex::new(200));
        let (backend, relayed) = stub_backend(Arc::clone(&delete)).await;
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let internal = Arc::new(FakeInternal {
            ping: Mutex::new(Ping::Result),
            probes: Mutex::new(0),
        });
        let gap = Arc::new(Gap::default());
        let passes: Shared<Vec<(CallContext, CanonicalCall)>> = Arc::default();
        let policy = Arc::new(FixturePolicy {
            decide: Mutex::new(Decide::Allow),
            passes: Arc::clone(&passes),
        });
        let dispatched: Shared<Vec<Dispatched>> = Arc::default();
        let hooked: Shared<Vec<String>> = Arc::default();
        let hook_results: Shared<Vec<Value>> = Arc::default();
        let release: Arc<Notify> = Arc::default();
        let registry = ToolRegistry::new(vec![
            Box::new(FixtureFamily {
                dispatched: Arc::clone(&dispatched),
                release: Arc::clone(&release),
            }),
            Box::new(FixtureSessionsTool(FixtureFamily {
                dispatched: Arc::clone(&dispatched),
                release: Arc::clone(&release),
            })),
        ])
        .expect("the fixture family composes");
        let entries: Vec<(ToolKey, Backend)> = registry
            .tools(SERVER)
            .map(|tool| (ToolKey::new(SERVER, tool.name()), backend_of(tool.name())))
            .chain(
                SESSION_TOOLS
                    .iter()
                    .map(|&tool| (ToolKey::new(SESSIONS_SERVER, tool), Backend::Native)),
            )
            .chain(
                native
                    .iter()
                    .map(|&(server, tool)| (ToolKey::new(server, tool), Backend::Native)),
            )
            .collect();
        let table = BackendTable::new(entries, Some(Arc::clone(&policy) as Arc<dyn PreDispatch>))
            .expect("Native entries with a bound policy build")
            .with_aliases(
                AliasTable::new([(SERVER_ALIAS.into(), SERVER.into())])
                    .expect("a single-hop alias table"),
            );
        let tools = NativeTools::new(registry, table, Arc::new(FixtureSessions))
            .with_post_dispatch(Arc::new(FixtureHook {
                seen: Arc::clone(&hooked),
                results: Arc::clone(&hook_results),
            }));
        extensions.insert(Arc::clone(&internal) as Arc<dyn InternalCall>);
        extensions.insert(Arc::clone(&gap) as Arc<dyn EffectBarrier>);
        extensions.insert(tools);
        let mut handles = ContextHandles::new(Some(receiver), epoch);
        handles.serve_pool = pool;
        let context = Arc::new(
            handles
                .install(extensions, GatewayMount::Native, no_node_name())
                .await,
        );
        let home = tempfile::tempdir().expect("a temporary gobby home");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.path().join("break_glass"))
            .expect("create the credential file");
        file.write_all(BREAK_GLASS.as_bytes())
            .expect("write the credential file");
        Self {
            context,
            backend,
            relayed,
            delete,
            internal,
            gap,
            status: Arc::new(status),
            policy,
            passes,
            dispatched,
            hooked,
            hook_results,
            release,
            home,
        }
    }

    /// The session table of the runtime the context holds.
    fn sessions(&self) -> Option<Arc<SessionTable>> {
        self.context
            .extension::<NativeRuntime>()
            .and_then(|runtime| runtime.sessions().cloned())
    }

    /// Opens the fixture entry for `owner` unless one is held: whether one is held after.
    fn ensure_entry(&self, owner: OwnerKey) -> bool {
        let Some(sessions) = self.sessions() else {
            return false;
        };
        if sessions.entry(SESSION).is_none() {
            let snapshot = sessions.snapshot();
            sessions.admit(SESSION, owner, &snapshot);
        }
        sessions.entry(SESSION).is_some()
    }

    fn door(&self, mount: GatewayMount, key: &'static str) -> FrontDoor {
        self.door_with(mount, key, None)
    }

    fn door_with(
        &self,
        mount: GatewayMount,
        key: &'static str,
        cookies: Option<Arc<SessionCookieVerifier>>,
    ) -> FrontDoor {
        self.door_with_routes(mount, key, cookies, &BTreeMap::new())
    }

    fn door_with_routes(
        &self,
        mount: GatewayMount,
        key: &'static str,
        cookies: Option<Arc<SessionCookieVerifier>>,
        routes: &BTreeMap<String, gobby_core::bootstrap::RouteBackend>,
    ) -> FrontDoor {
        let mut state = FrontDoorState {
            context: Arc::clone(&self.context),
            ..FrontDoorState::new(
                self.backend,
                BackendState::Down,
                auth(Arc::new(FixedKey(key))),
            )
        }
        .with_credential_home(self.home.path().to_owned());
        if let Some(cookies) = cookies {
            state = state.with_session_cookies(cookies);
        }
        let table = RouteTable::new(&mount.families(FAMILIES), routes, &state);
        FrontDoor::new(state, table)
    }

    fn decide(&self, decide: Decide) {
        *self.policy.decide.lock().expect("a decision") = decide;
    }

    fn ping(&self, ping: Ping) {
        *self.internal.ping.lock().expect("ping") = ping;
    }

    /// Takes what was observed since the last call.
    fn effects(&self) -> Effects {
        Effects {
            probes: std::mem::take(&mut *self.internal.probes.lock().expect("probes")),
            passes: take(&self.passes).len(),
            dispatched: take(&self.dispatched).len(),
            relayed: take(&self.relayed).len(),
        }
    }
}

// Requests and answers.

/// A `/mcp` request under construction: by default a POST in [`SESSION`] from an API key,
/// with every SDK header the native mount checks.
pub(crate) struct Probe {
    method: Method,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

pub(crate) fn bearer_key() -> String {
    format!("Bearer {}", api_key_format::generate())
}

/// The `tools/call` of `call_tool` with these wrapper arguments.
fn call_tool(id: u64, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "call_tool", "arguments": arguments}})
}

/// The wrapper arguments of a call to `tool` with `arguments`, as the fixture caller.
fn wrapper(tool: &str, arguments: Value) -> Value {
    json!({"server_name": SERVER, "tool_name": tool, "arguments": arguments, "session_id": CALLER_REF})
}

impl Probe {
    pub(crate) fn post(body: &Value) -> Self {
        Self {
            method: Method::POST,
            target: "/mcp".into(),
            headers: [
                ("host", HOST),
                ("origin", ORIGIN),
                ("accept", "application/json, text/event-stream"),
                ("content-type", "application/json"),
                ("mcp-session-id", SESSION),
                ("mcp-protocol-version", PROTOCOL),
            ]
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .chain([("authorization".to_owned(), bearer_key())])
            .collect(),
            body: body.to_string().into_bytes(),
        }
    }

    /// A call to `tool` with `arguments`.
    fn call(id: u64, tool: &str, arguments: Value) -> Self {
        Self::post(&call_tool(id, wrapper(tool, arguments)))
    }

    fn method(mut self, method: Method) -> Self {
        self.method = method;
        self
    }

    fn target(mut self, target: &str) -> Self {
        self.target = target.into();
        self
    }

    pub(crate) fn set(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(header, _)| header != name);
        self.headers.push((name.into(), value.into()));
        self
    }

    pub(crate) fn without(mut self, name: &str) -> Self {
        self.headers.retain(|(header, _)| header != name);
        self
    }

    pub(crate) fn raw(mut self, body: &[u8]) -> Self {
        self.body = body.to_vec();
        self
    }

    /// The body Python's stand-in answers this request with.
    pub(crate) fn relayed(&self) -> String {
        stub_body(&self.method, &self.body)
    }

    fn build(&self) -> Request<Body> {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            headers.append(
                HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                HeaderValue::from_str(value).expect("a header value"),
            );
        }
        if !self.body.is_empty() {
            headers.insert("content-length", HeaderValue::from(self.body.len()));
        }
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(self.target.as_str())
            .body(Body::from(self.body.clone()))
            .expect("a request");
        *request.headers_mut() = headers;
        request
    }
}

/// An answer: status, header pairs sorted, and body. A door that gave no answer within 30
/// seconds reads as status 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: String,
}

fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    pairs.sort();
    pairs
}

pub(crate) async fn send(door: &FrontDoor, probe: &Probe) -> Answer {
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
    let Ok(response) = tokio::time::timeout(
        Duration::from_secs(30),
        door.handle(probe.build(), peer, false),
    )
    .await
    else {
        return Answer {
            status: 0,
            headers: Vec::new(),
            body: String::new(),
        };
    };
    let status = response.status().as_u16();
    let headers = header_pairs(response.headers());
    let body = match response.into_body().collect().await {
        Ok(body) => String::from_utf8_lossy(&body.to_bytes()).into_owned(),
        Err(_) => "<the body broke>".into(),
    };
    Answer {
        status,
        headers,
        body,
    }
}

/// Python's `/mcp` answer to a `tools/call` with request id `id` whose result text is
/// `text`: one SSE event, framed and keyed as the SDK frames and keys it.
fn native(id: u64, text: &str, is_error: bool) -> String {
    let text = serde_json::to_string(text).expect("a JSON string");
    format!(
        "event: message\r\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"text\":{text},\"type\":\"text\"}}],\"isError\":{is_error}}}}}\r\n\r\n"
    )
}

/// The text Python's `call_tool` answers for [`echo_result`]: the result without its
/// `success` field, pretty-printed as the SDK prints it.
const ECHO_TEXT: &str = "{\n  \"text\": \"caf\u{e9}\",\n  \"seconds\": 300.0,\n  \"n\": 2\n}";

/// The headers the front door's CORS layer adds to an answer it makes for [`ORIGIN`].
fn decoration() -> Vec<(String, String)> {
    let mut response = Response::new(Body::empty());
    CorsPolicy::default().decorate(Some(&HeaderValue::from_static(ORIGIN)), &mut response);
    header_pairs(response.headers())
}

/// The headers of a native SSE answer in [`SESSION`]: the SDK's own, less `connection`,
/// which the front door strips from every relayed answer, plus the CORS decoration.
pub(crate) fn native_headers() -> Vec<(String, String)> {
    let mut headers = decoration();
    headers.extend(
        [
            ("cache-control", "no-cache, no-transform"),
            ("content-type", "text/event-stream"),
            ("mcp-session-id", SESSION),
            ("x-accel-buffering", "no"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    headers.sort();
    headers
}

/// What a row expects: a native answer with this text, a relay of the request whole,
/// before or after a probe, or the SDK's 404 with nothing relayed.
#[derive(Clone, Copy, Debug)]
enum Expect {
    Native(&'static str),
    Relay,
    RelayAfterProbe,
    NotFound,
}

impl Expect {
    fn status(self) -> u16 {
        match self {
            Self::Native(_) | Self::Relay | Self::RelayAfterProbe => 200,
            Self::NotFound => 404,
        }
    }
}

/// The answer body and effects `expect` means for `probe`.
fn expected(probe: &Probe, id: u64, expect: Expect) -> (String, Effects) {
    match expect {
        Expect::Native(text) => (
            native(id, text, false),
            Effects {
                probes: 1,
                passes: 1,
                dispatched: 1,
                relayed: 0,
            },
        ),
        Expect::Relay | Expect::RelayAfterProbe => (
            probe.relayed(),
            Effects {
                probes: usize::from(matches!(expect, Expect::RelayAfterProbe)),
                passes: 0,
                dispatched: 0,
                relayed: 1,
            },
        ),
        Expect::NotFound => (
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Session not found"}}"#
                .to_owned(),
            Effects {
                probes: 0,
                passes: 0,
                dispatched: 0,
                relayed: 0,
            },
        ),
    }
}

/// A body naming request id `id` for `tools/call` of `call_tool`, carrying an error member
/// with `code` beside the request members.
fn with_error_member(id: u64, code: &str) -> Vec<u8> {
    let params = json!({"name": "call_tool", "arguments": wrapper("native_echo", json!({}))});
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{params},\"error\":{{\"code\":{code},\"message\":\"x\"}}}}"
    )
    .into_bytes()
}

/// How a row prepares the fixture before its request.
#[derive(Clone, Copy, Debug)]
enum Prep {
    None,
    /// The entry is held by an unsettled DELETE from its owner.
    Closing,
    /// The probe's `ping` is answered 404.
    PingNotFound,
    /// The probe's `ping` is answered with a JSON-RPC error.
    PingError,
    /// The request comes from another key of the entry owner's user.
    ForeignKey,
}

/// A request is served natively only when it meets every interception condition. Each
/// failing condition relays the request whole, with no probe when the failure is found
/// before it and exactly one when the probe itself fails; the relayed answer is Python's,
/// and nothing is dispatched or passed to the policy.
#[tokio::test]
async fn only_a_request_meeting_every_interception_condition_is_served_natively() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let foreign = gateway.door(GatewayMount::Native, "key-2");
    let echo = |id| Probe::call(id, "native_echo", json!({}));
    let class_b = format!("gobby_session={BROWSER_COOKIE_PREFIX}fixture.token");
    let rows: Vec<(&str, Prep, Probe, u64, Expect)> = vec![
        ("every condition holds", Prep::None, echo(2), 2, Expect::Native(ECHO_TEXT)),
        ("query string", Prep::None, echo(3).target("/mcp?x=1"), 3, Expect::Native(ECHO_TEXT)),
        ("percent-encoded path", Prep::None, echo(4).target("/%6Dcp"), 4, Expect::Native(ECHO_TEXT)),
        (
            "break-glass",
            Prep::None,
            echo(5).without("authorization").set("x-gobby-break-glass", BREAK_GLASS),
            5,
            Expect::NotFound,
        ),
        (
            "class B cookie",
            Prep::None,
            echo(6).without("authorization").set("cookie", &class_b),
            6,
            Expect::Relay,
        ),
        ("GET", Prep::None, echo(7).method(Method::GET).raw(b""), 7, Expect::Relay),
        (
            "envelope protocol version",
            Prep::None,
            echo(8).set("mcp-protocol-version", "1999-01-01"),
            8,
            Expect::Relay,
        ),
        ("no session", Prep::None, echo(9).without("mcp-session-id"), 9, Expect::Relay),
        (
            "unknown session",
            Prep::None,
            echo(10).set("mcp-session-id", "fixture-session-unknown"),
            10,
            Expect::Relay,
        ),
        ("another key of the owner's user", Prep::ForeignKey, echo(11), 11, Expect::Relay),
        ("entry closing", Prep::Closing, echo(12), 12, Expect::Relay),
        ("unlisted host", Prep::None, echo(13).set("host", "evil.example.test"), 13, Expect::Relay),
        (
            "unlisted origin",
            Prep::None,
            echo(14).set("origin", "https://evil.example.test"),
            14,
            Expect::Relay,
        ),
        ("accept without SSE", Prep::None, echo(15).set("accept", "application/json"), 15, Expect::Relay),
        ("content type not JSON", Prep::None, echo(16).set("content-type", "text/plain"), 16, Expect::Relay),
        (
            "media type not lowercase",
            Prep::None,
            echo(17).set("content-type", "Application/JSON"),
            17,
            Expect::Relay,
        ),
        ("parse error", Prep::None, echo(18).raw(b"{not json"), 18, Expect::Relay),
        (
            "batch",
            Prep::None,
            echo(19).raw(format!("[{}]", call_tool(19, wrapper("native_echo", json!({})))).as_bytes()),
            19,
            Expect::Relay,
        ),
        (
            "notification",
            Prep::None,
            echo(20).raw(
                json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "call_tool", "arguments": wrapper("native_echo", json!({}))}})
                    .to_string()
                    .as_bytes(),
            ),
            20,
            Expect::Relay,
        ),
        (
            "error member with a zero-fraction code",
            Prep::None,
            echo(21).raw(&with_error_member(21, "\"1.0\"")),
            21,
            Expect::Relay,
        ),
        (
            "error member with a float code beyond 64 bits",
            Prep::None,
            echo(22).raw(&with_error_member(22, "1e20")),
            22,
            Expect::Native(ECHO_TEXT),
        ),
        (
            "another outer tool",
            Prep::None,
            echo(23).raw(
                json!({"jsonrpc": "2.0", "id": 23, "method": "tools/call", "params": {"name": "unlisted_tool", "arguments": {}}})
                    .to_string()
                    .as_bytes(),
            ),
            23,
            Expect::Relay,
        ),
        (
            "tools/list",
            Prep::None,
            echo(24).raw(json!({"jsonrpc": "2.0", "id": 24, "method": "tools/list"}).to_string().as_bytes()),
            24,
            Expect::Relay,
        ),
        ("Proxy inner tool", Prep::None, Probe::call(25, "proxy_tool", json!({})), 25, Expect::Relay),
        ("Compare inner tool", Prep::None, Probe::call(26, "compare_tool", json!({})), 26, Expect::Relay),
        ("unregistered inner tool", Prep::None, Probe::call(27, "missing_tool", json!({})), 27, Expect::Relay),
        (
            "no caller session",
            Prep::None,
            Probe::post(&call_tool(28, json!({"server_name": SERVER, "tool_name": "native_echo", "arguments": {}}))),
            28,
            Expect::Relay,
        ),
        (
            "unresolved caller session",
            Prep::None,
            Probe::post(&call_tool(
                29,
                json!({"server_name": SERVER, "tool_name": "native_echo", "arguments": {}, "session_id": "#99"}),
            )),
            29,
            Expect::Relay,
        ),
        ("probe answered 404", Prep::PingNotFound, echo(30), 30, Expect::RelayAfterProbe),
        ("probe answered an error", Prep::PingError, echo(31), 31, Expect::RelayAfterProbe),
        ("every condition holds, again", Prep::None, echo(32), 32, Expect::Native(ECHO_TEXT)),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (label, prep, probe, id, expect) in rows {
        let held = gateway.ensure_entry(api_key_owner("key-1"));
        let closing = match prep {
            Prep::Closing => gateway
                .sessions()
                .and_then(|sessions| sessions.begin_delete(SESSION, &api_key_owner("key-1"))),
            _ => None,
        };
        gateway.ping(match prep {
            Prep::PingNotFound => Ping::NotFound,
            Prep::PingError => Ping::Error,
            _ => Ping::Result,
        });
        let answer = send(
            if matches!(prep, Prep::ForeignKey) {
                &foreign
            } else {
                &door
            },
            &probe,
        )
        .await;
        if let (Some(token), Some(sessions)) = (closing, gateway.sessions()) {
            sessions.settle_delete(
                token,
                DeleteAnswer::Status(axum::http::StatusCode::FORBIDDEN),
            );
        }
        let entry = gateway
            .sessions()
            .is_some_and(|sessions| sessions.entry(SESSION).is_some());
        observed.push((
            label,
            held,
            answer.status,
            answer.body,
            gateway.effects(),
            entry,
        ));
        let (body, effects) = expected(&probe, id, expect);
        wanted.push((
            label,
            true,
            expect.status(),
            body,
            effects,
            !matches!(prep, Prep::PingNotFound),
        ));
    }
    assert_eq!(observed, wanted);
}

#[tokio::test]
async fn mcp_calls_without_native_authority_relay_the_entire_sessions_call() {
    use std::time::{SystemTime, UNIX_EPOCH};

    use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
    use gobby_daemon::front_door::admission::browser::BrowserTestingRegistry;
    use gobby_daemon::front_door::internal_call::VerifiedCredential;
    use gobby_daemon::mcp::intercept::{Interception, intercept};

    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    assert!(gateway.ensure_entry(api_key_owner("key-1")));
    let call = |id| {
        Probe::post(&call_tool(
            id,
            json!({
                "server_name": SESSIONS_SERVER,
                "tool_name": "get_handoff",
                "arguments": {"failed_attempt_id": "fixture", "reconcile_late_compact": true},
                "session_id": CALLER_REF,
            }),
        ))
    };
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let cookie = BrowserTestingRegistry::new().mint(
        "fixture-user",
        &AgentClaims {
            kind: "agent_run".into(),
            session_id: CALLER_SESSION.into(),
            project_id: CALLER_PROJECT.into(),
            machine_id: "fixture-machine".into(),
            agent_run_id: Some("4b000000-0000-4000-8000-0000000000cc".into()),
            managed_execution_id: None,
            iat: now,
            exp: now + 3600,
        },
    );
    let class_b = format!("gobby_session={cookie}");
    for (id, probe, expect) in [
        (
            2,
            call(2).without("authorization").set("cookie", &class_b),
            Expect::Relay,
        ),
        (
            3,
            call(3)
                .without("authorization")
                .set("x-gobby-break-glass", BREAK_GLASS),
            Expect::NotFound,
        ),
    ] {
        let answer = send(&door, &probe).await;
        let (body, effects) = expected(&probe, id, expect);
        assert_eq!(answer.status, expect.status(), "request {id}");
        assert_eq!(answer.body, body, "request {id}");
        let relayed: Vec<_> = (effects.relayed > 0)
            .then(|| Relayed {
                method: probe.method.clone(),
                target: probe.target.clone(),
                body: Bytes::copy_from_slice(&probe.body),
            })
            .into_iter()
            .collect();
        assert_eq!(
            gateway.relayed.lock().unwrap().as_slice(),
            relayed.as_slice(),
            "a relayed request {id} reaches Python with the original method, target and body"
        );
        assert_eq!(gateway.effects(), effects, "request {id}");
        assert!(
            gateway
                .sessions()
                .is_some_and(|sessions| sessions.entry(SESSION).is_some()),
            "request {id} keeps the entry"
        );
    }

    // The public POST relays under Python's browser owner. Check the native gateway
    // boundary independently with the confined admission and credential attached.
    let confined = call(6).without("authorization").set("cookie", &class_b);
    let mut request = confined.build();
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: CALLER_PROJECT.into(),
            session_id: Some(CALLER_SESSION.into()),
            run_id: Some("4b000000-0000-4000-8000-0000000000cc".into()),
            expires_at: now + 3600,
        })));
    request
        .extensions_mut()
        .insert(VerifiedCredential::BrowserConfinedCookie(cookie));
    let runtime = gateway.context.extension::<NativeRuntime>().unwrap();
    let headers = request.headers().clone();
    let Interception::Relay(relayed) = intercept(&runtime, request).await else {
        panic!("confined authority was intercepted");
    };
    assert!(
        relayed.headers() == &headers,
        "confined relay headers changed"
    );
    assert_eq!(
        relayed
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        confined.body.as_slice()
    );
    assert_eq!(
        gateway.effects(),
        Effects {
            probes: 0,
            passes: 0,
            dispatched: 0,
            relayed: 0
        }
    );

    // At the interception boundary a caller extension alone cannot authorize
    // native dispatch. The public admission layer rejects a headerless request.
    let unverified = call(4).without("authorization");
    let mut request = unverified.build();
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::ApiKey {
            user_id: "fixture-user".into(),
            machine_id: "fixture-machine".into(),
            key_id: "key-1".into(),
        }));
    let headers = request.headers().clone();
    let Interception::Relay(relayed) = intercept(&runtime, request).await else {
        panic!("unverified authority was intercepted");
    };
    assert_eq!(relayed.headers(), &headers);
    assert_eq!(
        relayed
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .as_ref(),
        unverified.body.as_slice()
    );
    assert_eq!(
        gateway.effects(),
        Effects {
            probes: 0,
            passes: 0,
            dispatched: 0,
            relayed: 0
        }
    );
    assert_eq!(send(&door, &unverified).await.status, 401);
    assert_eq!(
        gateway.effects(),
        Effects {
            probes: 0,
            passes: 0,
            dispatched: 0,
            relayed: 0
        }
    );

    let control = call(5);
    let native = send(&door, &control).await;
    let (body, effects) = expected(&control, 5, Expect::Native(ECHO_TEXT));
    assert_eq!(native.status, 200);
    assert_eq!(native.body, body);
    assert_eq!(gateway.effects(), effects);
}

#[tokio::test]
async fn sessions_mcp_gateway_preserves_an_explicit_target_separately_from_the_caller() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let target = "other-project#12";
    let rows = [
        (
            "register_session",
            json!({"external_id": "fixture", "project_id": "other-project"}),
        ),
        (
            "set_handoff",
            json!({"current_state": "fixture", "next_steps": ["continue"]}),
        ),
        ("get_handoff", json!({})),
        (
            "hold_session_claims",
            json!({"session_id": target, "reason": "fixture"}),
        ),
        ("release_session_claims_hold", json!({"session_id": target})),
        ("release_composer", json!({"session_id": target})),
        ("mark_loop_complete", json!({"session_id": target})),
        (
            STATUS_LINE_TOOL,
            json!({"session_id": target, "status_line": "fixture"}),
        ),
        ("feedback", json!({"observations": []})),
    ];
    assert_eq!(
        rows.each_ref().map(|(tool, _)| *tool).as_slice(),
        SESSION_TOOLS
    );
    for (index, (tool, arguments)) in rows.into_iter().enumerate() {
        let id = u64::try_from(index + 2).unwrap();
        let rpc = |session| {
            Probe::post(&call_tool(
                id,
                json!({
                    "server_name": SESSIONS_SERVER,
                    "tool_name": tool,
                    "arguments": arguments,
                    "session_id": session,
                }),
            ))
        };
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let probe = rpc(CALLER_REF);
        let answer = send(&door, &probe).await;
        assert_eq!(answer.status, 200, "{tool}");
        assert_eq!(
            gateway.dispatched.lock().unwrap().as_slice(),
            &[Dispatched {
                tool: tool.into(),
                arguments: arguments.clone(),
                session: Some(CALLER_SESSION.into()),
                project: Some(CALLER_PROJECT.into()),
            }],
            "{tool}",
        );
        let (body, effects) = expected(&probe, id, Expect::Native(ECHO_TEXT));
        assert_eq!(answer.body, body, "{tool}");
        assert_eq!(gateway.effects(), effects, "{tool}");

        let foreign_caller_claim = rpc(target);
        let answer = send(&door, &foreign_caller_claim).await;
        let (body, effects) = expected(&foreign_caller_claim, id, Expect::Relay);
        assert_eq!(answer.status, 200, "{tool}");
        assert_eq!(answer.body, body, "{tool}");
        assert_eq!(gateway.effects(), effects, "{tool}");
    }
}

/// A call meeting every other interception condition relays whole when the probe's `ping`
/// answer carries an error member, with or without a result beside it, as JSON or as an SSE
/// event: one probe, no policy pass, no dispatch, no post-dispatch hook call, Python's
/// answer, and the entry kept. A `ping` result alone serves the call natively.
#[tokio::test]
async fn a_ping_answer_carrying_an_error_member_relays_the_call_with_no_native_effect() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let rows = [
        (Ping::Result, 2, Expect::Native(ECHO_TEXT)),
        (Ping::Error, 3, Expect::RelayAfterProbe),
        (Ping::ErrorSse, 4, Expect::RelayAfterProbe),
        (Ping::ResultAndError, 5, Expect::RelayAfterProbe),
        (Ping::ResultAndErrorSse, 6, Expect::RelayAfterProbe),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (ping, id, expect) in rows {
        let held = gateway.ensure_entry(api_key_owner("key-1"));
        gateway.ping(ping);
        let probe = Probe::call(id, "native_echo", json!({}));
        let answer = send(&door, &probe).await;
        let hooked = take(&gateway.hooked).len();
        let entry = gateway
            .sessions()
            .is_some_and(|sessions| sessions.entry(SESSION).is_some());
        observed.push((
            ping,
            held,
            answer.status,
            answer.body,
            gateway.effects(),
            hooked,
            entry,
        ));
        let (body, effects) = expected(&probe, id, expect);
        let hooks = usize::from(matches!(expect, Expect::Native(_)));
        wanted.push((ping, true, 200, body, effects, hooks, true));
    }
    assert_eq!(observed, wanted);
}

/// One native call: the answer body, the policy passes, what was dispatched and relayed,
/// and the post-dispatch hook calls.
type Served = (
    String,
    Vec<(CallContext, CanonicalCall)>,
    Vec<Dispatched>,
    usize,
    Vec<String>,
);

async fn serve(gateway: &Gateway, door: &FrontDoor, probe: &Probe) -> Served {
    gateway.ensure_entry(api_key_owner("key-1"));
    let answer = send(door, probe).await;
    (
        answer.body,
        take(&gateway.passes),
        take(&gateway.dispatched),
        take(&gateway.relayed).len(),
        take(&gateway.hooked),
    )
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// The context every served call is seeded with: the resolved caller session and its
/// project.
fn caller() -> CallContext {
    CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into()))
}

fn dispatched(tool: &str, arguments: Value) -> Dispatched {
    Dispatched {
        tool: tool.into(),
        arguments,
        session: Some(CALLER_SESSION.into()),
        project: Some(CALLER_PROJECT.into()),
    }
}

/// Each native call passes the policy exactly once, in the caller's seeded context, and
/// its outcome decides the dispatch: an allowed call is dispatched as given; a denied one
/// is not, and answers the denial; a rewrite to a Native tool merges its arguments over the
/// call's and dispatches that tool without a second pass; a rewrite to a tool that is not
/// Native, and a policy that refuses, fails or misses its deadline, each end the call once
/// with the ordinary failure, with nothing dispatched or relayed.
#[tokio::test]
async fn the_policy_pass_runs_once_and_its_outcome_decides_the_dispatch() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let given = json!({"a": 1, "b": 2});
    let pass = vec![(
        caller(),
        CanonicalCall {
            server: SERVER.into(),
            tool: "native_echo".into(),
            arguments: object(given.clone()),
        },
    )];
    let rows = [
        (
            Decide::Allow,
            native(2, ECHO_TEXT, false),
            vec![dispatched("native_echo", given.clone())],
        ),
        (
            Decide::Deny,
            native(3, "Error: denied by the fixture policy", true),
            vec![],
        ),
        (
            Decide::RewriteToNative,
            native(4, "{\n  \"rewritten\": true\n}", false),
            vec![dispatched(
                "rewrite_target",
                json!({"a": 1, "b": 3, "c": 4}),
            )],
        ),
        (
            Decide::RewriteToProxy,
            native(
                5,
                &format!(
                    "Error: policy rewrote the call to {SERVER}:proxy_tool, which is not served natively"
                ),
                true,
            ),
            vec![],
        ),
        (
            Decide::Refuse,
            native(6, "Error: policy evaluation refused", true),
            vec![],
        ),
        (
            Decide::Fail,
            native(7, "Error: policy evaluation unavailable", true),
            vec![],
        ),
        (
            Decide::Stall,
            native(8, "Error: policy evaluation unavailable", true),
            vec![],
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (decide, body, dispatches)) in (2..).zip(rows) {
        gateway.decide(decide);
        let probe = Probe::call(id, "native_echo", given.clone());
        observed.push((decide, serve(&gateway, &door, &probe).await));
        let hooked = dispatches.iter().map(|call| call.tool.clone()).collect();
        wanted.push((decide, (body, pass.clone(), dispatches, 0, hooked)));
    }
    assert_eq!(observed, wanted);
}

/// A tool marked to relay with an argument is served natively without it. A call carrying
/// it, null included and however the wrapper nests it, relays whole with no probe, policy
/// pass or dispatch, and the argument means nothing to an unmarked tool.
#[tokio::test]
async fn a_call_carrying_the_argument_its_tool_relays_with_is_relayed_before_the_policy_pass() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let nested = |tool: &str, arguments: Value| {
        json!({
            "arguments": {"server_name": SERVER, "tool_name": tool, "arguments": arguments},
            "session_id": CALLER_REF,
        })
    };
    let rows = [
        (wrapper("marked_echo", json!({})), false),
        (wrapper("marked_echo", json!({"other": "x"})), false),
        (wrapper("marked_echo", json!({"marker": "x"})), true),
        (wrapper("marked_echo", json!({"marker": null})), true),
        (nested("marked_echo", json!({"marker": "x"})), true),
        (nested("marked_echo", json!({"other": "x"})), false),
        (wrapper("native_echo", json!({"marker": "x"})), false),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (arguments, relay)) in (2..).zip(rows) {
        gateway.ensure_entry(api_key_owner("key-1"));
        let probe = Probe::post(&call_tool(id, arguments.clone()));
        let answer = send(&door, &probe).await;
        observed.push((arguments.clone(), answer.body, gateway.effects()));
        let expect = if relay {
            Expect::Relay
        } else {
            Expect::Native(ECHO_TEXT)
        };
        let (body, effects) = expected(&probe, id, expect);
        wanted.push((arguments, body, effects));
    }
    assert_eq!(observed, wanted);
}

/// A natively served wrapper row: the answer text, the policy passes and the dispatches.
type ServedAs = (&'static str, usize, Vec<Dispatched>);

/// The `call_tool` wrapper reads its arguments as Python's `/mcp` tool does: a nested
/// route with both `arguments` and `args` is refused before the policy pass, a top-level
/// `args` is not a parameter and is ignored, and a JSON object string or a nested route is
/// unwrapped and dispatched. Arguments only Python's own readers can settle (an invalid
/// JSON string kept for target validation, a legacy escape, a list) and a call with no
/// tool are relayed.
#[tokio::test]
async fn the_wrapper_reads_its_arguments_as_pythons_mcp_tool_does() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let route = |extra: Value| {
        let mut wrapper = object(
            json!({"server_name": SERVER, "tool_name": "native_echo", "session_id": CALLER_REF}),
        );
        wrapper.extend(object(extra));
        Value::Object(wrapper)
    };
    let ambiguous = "Error: Ambiguous call_tool input in 'arguments.arguments,arguments.args': both 'arguments' and 'args' were provided; pass exactly one.";
    let rows: Vec<(&str, Value, Option<ServedAs>)> = vec![
        (
            "nested route with arguments and args",
            json!({"session_id": CALLER_REF, "arguments": {"server_name": SERVER, "tool_name": "native_echo", "arguments": {}, "args": {"b": 2}}}),
            Some((ambiguous, 0, vec![])),
        ),
        (
            "top-level args beside arguments",
            route(json!({"arguments": {"a": 1}, "args": {"b": 2}})),
            Some((
                ECHO_TEXT,
                1,
                vec![dispatched("native_echo", json!({"a": 1}))],
            )),
        ),
        (
            "a JSON object string",
            route(json!({"arguments": "{\"a\": 1}"})),
            Some((
                ECHO_TEXT,
                1,
                vec![dispatched("native_echo", json!({"a": 1}))],
            )),
        ),
        (
            "nested route",
            json!({"session_id": CALLER_REF, "arguments": {"server_name": SERVER, "tool_name": "native_echo", "arguments": {"a": 1}}}),
            Some((
                ECHO_TEXT,
                1,
                vec![dispatched("native_echo", json!({"a": 1}))],
            )),
        ),
        (
            "invalid JSON kept for the target",
            route(json!({"arguments": "{not-json"})),
            None,
        ),
        (
            "a legacy escape",
            route(json!({"arguments": "{\\\"a\\\":\\x31}"})),
            None,
        ),
        ("a list", route(json!({"arguments": [1]})), None),
        (
            "no tool",
            json!({"server_name": SERVER, "arguments": {}, "session_id": CALLER_REF}),
            None,
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (label, arguments, expect)) in (2..).zip(rows) {
        let probe = Probe::post(&call_tool(id, arguments));
        let (body, passes, calls, relayed, _) = serve(&gateway, &door, &probe).await;
        let probes = std::mem::take(&mut *gateway.internal.probes.lock().expect("probes"));
        observed.push((label, body, probes, passes.len(), calls, relayed));
        wanted.push(match expect {
            Some((text, passes, calls)) => {
                let is_error = text.starts_with("Error: ");
                (label, native(id, text, is_error), 1, passes, calls, 0)
            }
            None => (label, probe.relayed(), 0, 0, vec![], 1),
        });
    }
    assert_eq!(observed, wanted);
}

/// The Unicode name aliases the call_tool wrapper canonicalizer reads a `\N{...}` escape with.
const NAME_ALIASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gcore/contracts/unicode_name_aliases.v16.json"
));

/// A `\N{...}` escape is no JSON escape, so a wrapper `arguments` string that writes one
/// needs Python's legacy escape decoder, the only reader that consults the Unicode name
/// aliases. For every alias in the gmcp contract, spelled as the contract keys it and in
/// lower case, a call to a Native tool is relayed whole by both mounts: Python receives the
/// request's own bytes, once, with no probe, policy pass, dispatch or hook, and its answer
/// comes back.
#[tokio::test]
async fn every_unicode_name_alias_escape_is_relayed_whole_on_both_mounts() {
    let gateway = Gateway::new().await;
    let doors = [
        gateway.door(GatewayMount::Native, "key-1"),
        gateway.door(GatewayMount::Proxy, "key-1"),
    ];
    let table: Value = serde_json::from_str(NAME_ALIASES).expect("the gmcp alias contract");
    let names: Vec<String> = table["aliases"]
        .as_object()
        .expect("an alias table")
        .keys()
        .flat_map(|name| [name.clone(), name.to_ascii_lowercase()])
        .collect();
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, name) in (2..).zip(&names) {
        let arguments = json!({
            "server_name": SERVER,
            "tool_name": "native_echo",
            "session_id": CALLER_REF,
            "arguments": format!("{{\"a\": \"\\N{{{name}}}\"}}"),
        });
        let probe = Probe::post(&call_tool(id, arguments));
        for door in &doors {
            gateway.ensure_entry(api_key_owner("key-1"));
            let answer = send(door, &probe).await;
            let received: Vec<(Method, Bytes)> = take(&gateway.relayed)
                .into_iter()
                .map(|relayed| (relayed.method, relayed.body))
                .collect();
            observed.push((
                name.clone(),
                answer.body,
                received,
                std::mem::take(&mut *gateway.internal.probes.lock().expect("probes")),
                take(&gateway.passes).len(),
                take(&gateway.dispatched),
                take(&gateway.hooked),
            ));
            wanted.push((
                name.clone(),
                probe.relayed(),
                vec![(Method::POST, Bytes::from(probe.body.clone()))],
                0,
                0,
                vec![],
                vec![],
            ));
        }
    }
    assert_eq!((names.len(), observed), (2 * 477, wanted));
}

/// A wait tool's timeout above the wrapper limit is capped before dispatch, and the cap is
/// reported under `_mcp_metadata`; a timeout within the limit passes unchanged; a timeout
/// that is not positive is refused after the policy pass, with nothing dispatched.
#[tokio::test]
async fn a_wait_timeout_is_capped_or_refused_as_the_wrapper_contract_says() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let capped = "{\n  \"output\": \"done\",\n  \"_mcp_metadata\": {\n    \"requested_timeout_seconds\": 900.0,\n    \"effective_timeout_seconds\": 300.0,\n    \"wait_timeout_capped_by_mcp_wrapper\": true\n  }\n}";
    let rows = [
        (
            json!({"timeout": 900}),
            native(2, capped, false),
            vec![dispatched(wait, json!({"timeout": 300.0}))],
        ),
        (
            json!({"timeout": 120}),
            native(3, "{\n  \"output\": \"done\"\n}", false),
            vec![dispatched(wait, json!({"timeout": 120}))],
        ),
        (
            json!({"timeout": -10}),
            native(4, "Error: Invalid wait timeout: -10", true),
            vec![],
        ),
        (
            json!({"timeout": 0}),
            native(5, "Error: Invalid wait timeout: 0", true),
            vec![],
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (arguments, body, calls)) in (2..).zip(rows) {
        let probe = Probe::call(id, wait, arguments.clone());
        let (answer, passes, seen, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((arguments.clone(), answer, passes.len(), seen, relayed));
        wanted.push((arguments, body, 1, calls, 0));
    }
    assert_eq!(observed, wanted);
}

/// A wait tool that has not answered by its timeout plus the wrapper's grace is answered
/// with the wrapper's timeout payload, less its `success` field, while the call itself is
/// left running. The request does no socket I/O, so the clock is paused.
#[tokio::test(start_paused = true)]
async fn a_wait_tool_past_its_guard_gets_the_wrapper_timeout_payload() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let timed_out = format!(
        "{{\n  \"completed\": false,\n  \"timeout_seconds\": 300.0,\n  \"effective_timeout_seconds\": 300.0,\n  \"mcp_wrapper_timeout\": true,\n  \"background_call_continues\": true,\n  \"tool_name\": \"{wait}\",\n  \"_mcp_metadata\": {{\n    \"requested_timeout_seconds\": 900.0,\n    \"effective_timeout_seconds\": 300.0,\n    \"wait_timeout_capped_by_mcp_wrapper\": true\n  }}\n}}"
    );
    let probe = Probe::call(2, wait, json!({"timeout": 900, "stall": true}));
    let held = gateway.ensure_entry(api_key_owner("key-1"));
    let peer = PEER.parse().expect("a fixture peer");
    let started = tokio::time::Instant::now();
    let response = tokio::time::timeout(
        Duration::from_secs(306),
        door.handle(probe.build(), peer, false),
    )
    .await
    .expect("the native wait guard should answer within 305 seconds");
    let elapsed = started.elapsed();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.expect("SSE body");
    let text = String::from_utf8(body.to_bytes().to_vec()).expect("UTF-8 SSE");
    assert_eq!(
        (
            held,
            elapsed,
            status,
            text,
            take(&gateway.dispatched),
            take(&gateway.relayed).len()
        ),
        (
            true,
            Duration::from_secs(305),
            200,
            native(2, &timed_out, false),
            vec![dispatched(wait, json!({"timeout": 300.0, "stall": true}))],
            0
        )
    );
}

/// A native answer has Python's `/mcp` shape: a success loses its `success` field and is
/// pretty-printed as the SDK prints it; a returned failure is flattened to its error, hint
/// and schema; a handler error is flattened to its message. Each is one SSE event with the
/// SDK's headers and the front door's CORS decoration, and nothing else, and each runs the
/// post-dispatch hook once.
#[tokio::test]
async fn native_answers_have_pythons_mcp_shapes_and_headers() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let flattened = "Error: bad input\n\ntry again\n\nCorrect schema:\n{\n  \"type\": \"object\",\n  \"description\": \"caf\\u00e9\",\n  \"default\": 300.0\n}";
    let rows = [
        ("native_echo", native(2, ECHO_TEXT, false)),
        ("native_refused", native(3, flattened, true)),
        ("native_failing", native(4, "Error: fixture failure", true)),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (tool, body)) in (2..).zip(rows) {
        gateway.ensure_entry(api_key_owner("key-1"));
        let answer = send(&door, &Probe::call(id, tool, json!({}))).await;
        observed.push((tool, answer, take(&gateway.hooked)));
        wanted.push((
            tool,
            Answer {
                status: 200,
                headers: native_headers(),
                body,
            },
            vec![tool.to_owned()],
        ));
    }
    assert_eq!(observed, wanted);
}

/// What arms the gap between probe and commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InGap {
    Nothing,
    OwnersDelete,
    Publish,
    CoalescedPair,
}

/// A session that dies between the probe and the commit, after the policy pass, ends the
/// call once with the SDK's 404 for a dead session: a DELETE from its owner, a backend
/// publish, and two publishes that coalesce back to the first value each leave nothing
/// dispatched and nothing relayed.
#[tokio::test]
async fn a_session_dying_after_the_policy_pass_answers_one_404_and_dispatches_nothing() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let dead = session_not_found();
    let mut dead_headers = decoration();
    dead_headers.extend(header_pairs(dead.headers()));
    dead_headers.sort();
    let dead_body = dead
        .into_body()
        .collect()
        .await
        .map(|body| String::from_utf8_lossy(&body.to_bytes()).into_owned())
        .unwrap_or_default();
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, gap) in (2..).zip([
        InGap::Nothing,
        InGap::OwnersDelete,
        InGap::Publish,
        InGap::CoalescedPair,
    ]) {
        let held = gateway.ensure_entry(api_key_owner("key-1"));
        let sessions = gateway.sessions();
        let status = Arc::clone(&gateway.status);
        match gap {
            InGap::Nothing => {}
            InGap::OwnersDelete => gateway.gap.arm(move || {
                if let Some(sessions) = sessions {
                    sessions.begin_delete(SESSION, &api_key_owner("key-1"));
                }
            }),
            InGap::Publish => gateway.gap.arm(move || {
                let _ = status.send(BackendStatus::Stopped);
            }),
            InGap::CoalescedPair => gateway.gap.arm(move || {
                let _ = status.send(BackendStatus::Stopped);
                let _ = status.send(BackendStatus::Starting { pid: 100 });
            }),
        }
        let answer = send(&door, &Probe::call(id, "native_echo", json!({}))).await;
        observed.push((gap, held, answer, gateway.effects()));
        let answer = match gap {
            InGap::Nothing => Answer {
                status: 200,
                headers: native_headers(),
                body: native(id, ECHO_TEXT, false),
            },
            _ => Answer {
                status: 404,
                headers: dead_headers.clone(),
                body: dead_body.clone(),
            },
        };
        let dispatched = usize::from(gap == InGap::Nothing);
        wanted.push((
            gap,
            true,
            answer,
            Effects {
                probes: 1,
                passes: 1,
                dispatched,
                relayed: 0,
            },
        ));
        if let Some(sessions) = gateway.sessions() {
            let incarnation = sessions.entry(SESSION).map(|entry| entry.incarnation);
            sessions.relayed_not_found(SESSION, incarnation);
        }
    }
    assert_eq!(observed, wanted);
}

/// After a DELETE Python rejected, the next call on the still-live session is served
/// natively once; after a DELETE whose outcome is unknown, a call whose probe meets a dead
/// session relays and the entry is dropped.
#[tokio::test]
async fn a_rejected_delete_leaves_the_session_served_and_an_ambiguous_one_revalidates() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let delete = Probe::post(&json!({})).method(Method::DELETE).raw(b"");
    let mut observed = Vec::new();
    for (id, (status, ping)) in (2..).zip([(403, Ping::Result), (503, Ping::NotFound)]) {
        let held = gateway.ensure_entry(api_key_owner("key-1"));
        *gateway.delete.lock().expect("delete status") = status;
        let deleted = send(&door, &delete).await.status;
        let _ = gateway.effects();
        gateway.ping(ping);
        let probe = Probe::call(id, "native_echo", json!({}));
        let answer = send(&door, &probe).await;
        let entry = gateway
            .sessions()
            .is_some_and(|sessions| sessions.entry(SESSION).is_some());
        observed.push((held, deleted, answer.body, gateway.effects(), entry));
        gateway.ping(Ping::Result);
    }
    let relayed_call = Probe::call(3, "native_echo", json!({})).relayed();
    assert_eq!(
        observed,
        vec![
            (
                true,
                403,
                native(2, ECHO_TEXT, false),
                Effects {
                    probes: 1,
                    passes: 1,
                    dispatched: 1,
                    relayed: 0
                },
                true
            ),
            (
                true,
                503,
                relayed_call,
                Effects {
                    probes: 1,
                    passes: 0,
                    dispatched: 0,
                    relayed: 1
                },
                false
            ),
        ]
    );
}

/// With a live session and a Native tool, the spellings that are not the `/mcp` endpoint
/// and an upgrade on `/mcp` each answer exactly as the compiled default door does, with no
/// probe and nothing dispatched; the endpoint itself is served natively.
#[tokio::test]
async fn fall_through_spellings_and_upgrades_are_never_served_natively() {
    let gateway = Gateway::new().await;
    let native_door = gateway.door(GatewayMount::Native, "key-1");
    let default_door = gateway.door(GatewayMount::Proxy, "key-1");
    let echo = |id| Probe::call(id, "native_echo", json!({}));
    let upgrade = |id| {
        echo(id)
            .method(Method::GET)
            .raw(b"")
            .set("connection", "upgrade")
            .set("upgrade", "websocket")
            .set("sec-websocket-version", "13")
            .set("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA==")
    };
    let rows = [
        ("/mcp", echo(2)),
        ("/mcp/", echo(3).target("/mcp/")),
        ("/mcp/x", echo(4).target("/mcp/x")),
        ("upgrade on /mcp", upgrade(5)),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (label, probe) in rows {
        gateway.ensure_entry(api_key_owner("key-1"));
        let fallback = send(&default_door, &probe).await;
        let _ = gateway.effects();
        let answer = send(&native_door, &probe).await;
        let effects = gateway.effects();
        observed.push((
            label,
            answer.status,
            answer.body,
            effects.probes,
            effects.dispatched,
        ));
        if label == "/mcp" {
            wanted.push((label, 200, native(2, ECHO_TEXT, false), 1, 1));
        } else {
            wanted.push((label, fallback.status, fallback.body, 0, 0));
        }
    }
    assert_eq!(observed, wanted);
}

/// A class A cookie meeting every condition is served natively in the session its cookie
/// session opened; an API key of another user naming that session is answered that the
/// session is not found, with nothing relayed. The class A session lives in a run database
/// on the test hub.
#[test]
fn a_class_a_cookie_meeting_every_condition_is_served_natively() {
    // A fixed fixture value with no secret in it.
    let token = "class-a-intercept-fixture-".repeat(3);
    let run = class_a_database(&token);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-intercept-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
        let gateway = Gateway::new().await;
        let door = gateway.door_with(GatewayMount::Native, "key-1", Some(verifier));
        let owner = OwnerKey::Browser {
            user_id: CLASS_A_USER.into(),
            cookie_session: token_hash(&token),
        };
        let held = gateway.ensure_entry(owner);
        let cookie = Probe::call(2, "native_echo", json!({}))
            .without("authorization")
            .set("cookie", &format!("gobby_session={token}"));
        let by_cookie = send(&door, &cookie).await.body;
        let cookie_effects = gateway.effects();
        let key = Probe::call(3, "native_echo", json!({}));
        let by_key = send(&door, &key).await.body;
        assert_eq!(
            (held, by_cookie, cookie_effects, by_key, gateway.effects()),
            (
                true,
                native(2, ECHO_TEXT, false),
                Effects {
                    probes: 1,
                    passes: 1,
                    dispatched: 1,
                    relayed: 0
                },
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Session not found"}}"#
                    .to_owned(),
                Effects {
                    probes: 0,
                    passes: 0,
                    dispatched: 0,
                    relayed: 0
                }
            )
        );
    });
}

#[tokio::test]
async fn a_text_parameter_that_python_preparses_as_a_container_relays() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let rows = [
        ("[NaN]", true),
        (" [1e999]", true),
        (r#"{"a": NaN}"#, true),
        ("[1]", true),
        ("fixture intent", false),
    ];
    let mut answers = Vec::new();
    let mut expected = Vec::new();
    for (id, (intent, relay)) in (2..).zip(rows) {
        gateway.ensure_entry(api_key_owner("key-1"));
        let mut arguments = wrapper("native_echo", json!({}));
        arguments["intent"] = json!(intent);
        let probe = Probe::post(&call_tool(id, arguments));
        let answer = send(&door, &probe).await;
        answers.push((intent, answer.body, gateway.effects().relayed));
        expected.push(if relay {
            (intent, probe.relayed(), 1)
        } else {
            (intent, native(id, ECHO_TEXT, false), 0)
        });
    }
    assert_eq!(answers, expected);
}

#[tokio::test]
async fn failure_text_and_wait_refusals_use_pythons_float_spelling() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let failure = Probe::call(2, "native_float_failure", json!({}));
    let wait = Probe::call(3, wait_tool(), json!({"timeout": -1e-7}));
    gateway.ensure_entry(api_key_owner("key-1"));
    let answers = (
        send(&door, &failure).await.body,
        send(&door, &wait).await.body,
    );
    assert_eq!(
        answers,
        (
            native(
                2,
                "Error: 1e+20\n\n1e-07\n\nCorrect schema:\n{\n  \"examples\": [\n    1e+20,\n    1e-07\n  ],\n  \"description\": \"caf\\u00e9\"\n}",
                true,
            ),
            native(3, "Error: Invalid wait timeout: -1e-07", true),
        )
    );
}

/// Each raw wait timeout with the refusal text Python prints for it, and whether that
/// timeout was dispatched. Python strips the text before `float()` reads it, and refuses
/// with `{raw_timeout!r}` (stdio_proxy.py:540-550).
async fn wait_refusals(
    rows: &[(&'static str, &'static str)],
) -> (Vec<RefusalRow>, Vec<RefusalRow>) {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    gateway.ensure_entry(api_key_owner("key-1"));
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (raw, text)) in (2..).zip(rows) {
        let probe = Probe::call(id, wait_tool(), json!({"timeout": raw}));
        let body = send(&door, &probe).await.body;
        observed.push((*raw, body, take(&gateway.dispatched).len()));
        wanted.push((*raw, native(id, text, true), 0));
    }
    (observed, wanted)
}

/// A row's input, the answer body and the number of dispatches.
type RefusalRow = (&'static str, String, usize);

/// Each failure's `error` and `hint` with the text Python flattens it to: an f-string's
/// `str()` of a list or dict spells each member with `repr()` (server.py:359-373).
async fn flattened_failures(rows: &[(Value, &'static str)]) -> (Vec<String>, Vec<String>) {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    gateway.ensure_entry(api_key_owner("key-1"));
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (arguments, text)) in (2..).zip(rows) {
        let probe = Probe::call(id, "native_echoed_failure", arguments.clone());
        observed.push(send(&door, &probe).await.body);
        wanted.push(native(id, text, true));
    }
    (observed, wanted)
}

#[tokio::test]
async fn a_wait_refusal_escapes_non_printable_characters_as_pythons_repr_does() {
    // Python's `repr()` escapes every character `str.isprintable()` refuses, not only
    // ASCII control characters.
    let (observed, wanted) = wait_refusals(&[
        ("\u{a0}0", "Error: Invalid wait timeout: '\\xa00'"),
        ("\u{85}0", "Error: Invalid wait timeout: '\\x850'"),
        ("\u{2028}0", "Error: Invalid wait timeout: '\\u20280'"),
    ])
    .await;
    assert_eq!(observed, wanted);
}

#[tokio::test]
async fn a_flattened_list_or_dict_failure_escapes_non_printable_members_as_pythons_str_does() {
    let (observed, wanted) = flattened_failures(&[(
        json!({"error": ["\u{a0}", "\u{2028}", "\u{ad}"], "hint": {"k\u{85}": "\u{ad}"}}),
        "Error: ['\\xa0', '\\u2028', '\\xad']\n\n{'k\\x85': '\\xad'}",
    )])
    .await;
    assert_eq!(observed, wanted);
}

#[tokio::test]
async fn ascii_control_characters_in_a_wait_refusal_or_flattened_failure_print_as_pythons_do() {
    let waits = wait_refusals(&[
        (" 0", "Error: Invalid wait timeout: ' 0'"),
        ("\t0", "Error: Invalid wait timeout: '\\t0'"),
        ("-1", "Error: Invalid wait timeout: '-1'"),
    ])
    .await;
    let failures = flattened_failures(&[(
        json!({"error": ["\u{7}", "plain"], "hint": {"a": "b\u{1f}"}}),
        "Error: ['\\x07', 'plain']\n\n{'a': 'b\\x1f'}",
    )])
    .await;
    assert_eq!((waits.0, failures.0), (waits.1, failures.1));
}

#[tokio::test]
async fn a_flattened_list_or_dict_failure_escapes_unassigned_code_points_as_pythons_str_does() {
    // Unassigned code points, in the Basic Multilingual Plane, a supplementary plane, and a
    // supplementary-plane noncharacter, fail `str.isprintable()`, so `repr()` escapes them.
    // A wait refusal never carries one: `float()` refuses the text, so it is not refused.
    let (observed, wanted) = flattened_failures(&[(
        json!({"error": ["\u{378}", "\u{e0080}"], "hint": {"k\u{378}": "\u{1ffff}"}}),
        "Error: ['\\u0378', '\\U000e0080']\n\n{'k\\u0378': '\\U0001ffff'}",
    )])
    .await;
    assert_eq!(observed, wanted);
}

#[tokio::test]
async fn assigned_letters_and_astral_symbols_in_a_flattened_failure_print_as_pythons_str_does() {
    let (observed, wanted) = flattened_failures(&[(
        json!({"error": ["\u{377}", "\u{1f600}"], "hint": {"k\u{377}": "\u{1f600}"}}),
        "Error: ['\u{377}', '\u{1f600}']\n\n{'k\u{377}': '\u{1f600}'}",
    )])
    .await;
    assert_eq!(observed, wanted);
}

/// A 30-digit integer: beyond both 64-bit ranges, so serde_json holds it as a float.
const BEYOND_64_BITS: &str = "123456789012345678901234567890";

/// The `tools/call` of `call_tool` written as text: request id `id` and the wrapper
/// `arguments` text for a call to `tool`, so a literal reaches the door as written.
fn raw_call(id: &str, tool: &str, arguments: &str) -> Probe {
    raw_wrapper(
        id,
        &format!(
            r#"{{"server_name": "{SERVER}", "tool_name": "{tool}", "session_id": "{CALLER_REF}", "arguments": {arguments}}}"#
        ),
    )
}

/// The `tools/call` of `call_tool` with request id `id` and the wrapper parameters text.
fn raw_wrapper(id: &str, parameters: &str) -> Probe {
    Probe::post(&Value::Null).raw(
        format!(
            r#"{{"jsonrpc": "2.0", "id": {id}, "method": "tools/call", "params": {{"name": "call_tool", "arguments": {parameters}}}}}"#
        )
        .as_bytes(),
    )
}

/// The SDK reads a request with Python's JSON parser, which builds an exact `int` for every
/// integer literal: `-0` is the integer 0, and an integer past 64 bits keeps every digit
/// (read-only probe of the worktree's `/mcp` SDK app over hand-written bodies). serde_json holds
/// both as floats, so a native answer would spell them as floats, refuse a wait timeout of
/// `-0` as `-0.0` (Python's refusal text is `0`, stdio_proxy.py:542-550), or hand the
/// handler a rounded value. Each such request relays whole, with nothing dispatched: in the
/// wrapper's arguments, in a JSON-object string of them (Python's pre-parse), in a nested
/// route's string arguments, and in the request id the answer echoes.
#[tokio::test]
async fn an_integer_literal_python_reads_exactly_relays_with_nothing_dispatched() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let big = BEYOND_64_BITS;
    let rows = [
        ("wait timeout -0", raw_call("2", wait, r#"{"timeout": -0}"#)),
        (
            "wait timeout past 64 bits",
            raw_call("3", wait, &format!(r#"{{"timeout": {big}}}"#)),
        ),
        (
            "negative wait timeout past 64 bits",
            raw_call("4", wait, &format!(r#"{{"timeout": -{big}}}"#)),
        ),
        ("argument -0", raw_call("5", "native_echo", r#"{"n": -0}"#)),
        (
            "argument past 64 bits",
            raw_call("6", "native_echo", &format!(r#"{{"n": {big}}}"#)),
        ),
        (
            "nested argument -0",
            raw_call("7", "native_echo", r#"{"outer": [{"n": -0}]}"#),
        ),
        (
            "a JSON-object string carrying -0",
            raw_call("8", "native_echo", r#""{\"n\": -0}""#),
        ),
        (
            "a nested route's string arguments carrying -0",
            raw_wrapper(
                "9",
                &format!(
                    r#"{{"session_id": "{CALLER_REF}", "arguments": {{"server_name": "{SERVER}", "tool_name": "native_echo", "arguments": "{{\"n\": -0}}"}}}}"#
                ),
            ),
        ),
        ("request id -0", raw_call("-0", "native_echo", "{}")),
        (
            "request id past 64 bits",
            raw_call(big, "native_echo", "{}"),
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (label, probe) in rows {
        let (body, passes, calls, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((label, body, passes.len(), calls, relayed));
        wanted.push((label, probe.relayed(), 0, vec![], 1));
    }
    assert_eq!(observed, wanted);
}

/// A float literal reads as the same float in Python and serde_json, and a string that
/// spells an integer is a string, so each is served natively: `-0.0` is refused as Python
/// prints it, `1e30` is capped (stdio_proxy.py:542-550, wait_tools.py:131-153), and the
/// strings reach the handler unchanged.
#[tokio::test]
async fn a_float_literal_or_a_string_spelling_an_integer_is_served_natively() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let big = BEYOND_64_BITS;
    let capped = "{\n  \"output\": \"done\",\n  \"_mcp_metadata\": {\n    \"requested_timeout_seconds\": 1e+30,\n    \"effective_timeout_seconds\": 300.0,\n    \"wait_timeout_capped_by_mcp_wrapper\": true\n  }\n}";
    let rows = [
        (
            raw_call("2", wait, r#"{"timeout": -0.0}"#),
            native(2, "Error: Invalid wait timeout: -0.0", true),
            1,
            vec![],
        ),
        (
            raw_call("3", wait, r#"{"timeout": 1e30}"#),
            native(3, capped, false),
            1,
            vec![dispatched(wait, json!({"timeout": 300.0}))],
        ),
        (
            raw_call("4", "native_echo", r#"{"n": "-0"}"#),
            native(4, ECHO_TEXT, false),
            1,
            vec![dispatched("native_echo", json!({"n": "-0"}))],
        ),
        (
            raw_call("5", "native_echo", &format!(r#"{{"n": "{big}"}}"#)),
            native(5, ECHO_TEXT, false),
            1,
            vec![dispatched("native_echo", json!({"n": big}))],
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (probe, body, passes, calls) in rows {
        let (answer, seen_passes, seen, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((answer, seen_passes.len(), seen, relayed));
        wanted.push((body, passes, calls, 0));
    }
    assert_eq!(observed, wanted);
}

/// A wait timeout given as null falls back to `timeout_seconds` for the refusal, as
/// Python's wrapper reads it (`arg_map.get("timeout")`, then `timeout_seconds`,
/// stdio_proxy.py:537-550): one that is not positive is refused after the policy pass, with
/// nothing dispatched.
#[tokio::test]
async fn a_null_wait_timeout_falls_back_to_timeout_seconds_for_the_refusal() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let rows = [
        (
            json!({"timeout": null, "timeout_seconds": -1}),
            native(2, "Error: Invalid wait timeout: -1", true),
        ),
        (
            json!({"timeout": null, "timeout_seconds": 0}),
            native(3, "Error: Invalid wait timeout: 0", true),
        ),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (arguments, body)) in (2..).zip(rows) {
        let probe = Probe::call(id, wait, arguments.clone());
        let (answer, passes, seen, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((arguments.clone(), answer, passes.len(), seen, relayed));
        wanted.push((arguments, body, 1, vec![], 0));
    }
    assert_eq!(observed, wanted);
}

/// A null wait timeout beside a positive `timeout_seconds` is dispatched unchanged and
/// never capped: Python's client guard reads the `timeout` key once it is present, null
/// included, and waits the wrapper limit (wait_tools.py:131-153).
#[tokio::test]
async fn a_null_wait_timeout_beside_a_positive_timeout_seconds_is_dispatched_unchanged() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let done = "{\n  \"output\": \"done\"\n}";
    let rows = [
        json!({"timeout": null, "timeout_seconds": 5}),
        json!({"timeout": null, "timeout_seconds": 900}),
        json!({"timeout": null}),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, arguments) in (2..).zip(rows) {
        let probe = Probe::call(id, wait, arguments.clone());
        let (answer, passes, seen, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((answer, passes.len(), seen, relayed));
        wanted.push((
            native(id, done, false),
            1,
            vec![dispatched(wait, arguments)],
            0,
        ));
    }
    assert_eq!(observed, wanted);
}

/// A stalled wait with a null timeout and a short `timeout_seconds` is guarded for the
/// wrapper limit plus its grace, not for `timeout_seconds`: Python's client guard reads the
/// present `timeout` key, null included, as the limit (wait_tools.py:131-147). The request
/// does no socket I/O, so the clock is paused.
#[tokio::test(start_paused = true)]
async fn a_stalled_wait_with_a_null_timeout_is_guarded_for_the_wrapper_limit() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let timed_out = format!(
        "{{\n  \"completed\": false,\n  \"timeout_seconds\": 300.0,\n  \"effective_timeout_seconds\": 300.0,\n  \"mcp_wrapper_timeout\": true,\n  \"background_call_continues\": true,\n  \"tool_name\": \"{wait}\"\n}}"
    );
    let arguments = json!({"timeout": null, "timeout_seconds": 5, "stall": true});
    let probe = Probe::call(2, wait, arguments.clone());
    let held = gateway.ensure_entry(api_key_owner("key-1"));
    let peer = PEER.parse().expect("a fixture peer");
    let started = tokio::time::Instant::now();
    let response = tokio::time::timeout(
        Duration::from_secs(306),
        door.handle(probe.build(), peer, false),
    )
    .await
    .expect("the native wait guard should answer within 305 seconds");
    let elapsed = started.elapsed();
    let body = response.into_body().collect().await.expect("SSE body");
    let text = String::from_utf8(body.to_bytes().to_vec()).expect("UTF-8 SSE");
    assert_eq!(
        (held, elapsed, text, take(&gateway.dispatched)),
        (
            true,
            Duration::from_secs(305),
            native(2, &timed_out, false),
            vec![dispatched(wait, arguments)]
        )
    );
}

/// Python's `float()` reads every Unicode decimal digit as its ASCII digit and strips
/// Unicode whitespace, so a wait timeout written in Arabic-Indic, Devanagari or full-width
/// digits that reads as zero or less is refused with its raw text, with nothing dispatched
/// (stdio_proxy.py:542-550; read-only probe of the worktree's Python over each text).
#[tokio::test]
async fn a_wait_timeout_in_unicode_decimal_digits_that_is_not_positive_is_refused() {
    let (observed, wanted) = wait_refusals(&[
        ("\u{660}", "Error: Invalid wait timeout: '\u{660}'"),
        ("\u{966}", "Error: Invalid wait timeout: '\u{966}'"),
        ("\u{ff10}", "Error: Invalid wait timeout: '\u{ff10}'"),
        ("-\u{665}", "Error: Invalid wait timeout: '-\u{665}'"),
        (
            "\u{660}.\u{660}",
            "Error: Invalid wait timeout: '\u{660}.\u{660}'",
        ),
        (
            "\u{3000}\u{660}\u{3000}",
            "Error: Invalid wait timeout: '\\u3000\u{660}\\u3000'",
        ),
    ])
    .await;
    assert_eq!(observed, wanted);
}

/// A wait timeout in Unicode decimal digits above the wrapper limit, mixed with ASCII
/// digits, with an exponent, or with an underscore between two digits, reads as Python's
/// `float()` reads it and is capped before dispatch (wait_tools.py:131-153).
#[tokio::test]
async fn a_wait_timeout_in_unicode_decimal_digits_above_the_limit_is_capped() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let rows = [
        ("\u{669}\u{660}\u{660}", "900.0"),
        ("\u{96f}\u{966}\u{966}", "900.0"),
        ("\u{ff19}\u{ff10}\u{ff10}", "900.0"),
        ("\u{669}0\u{660}", "900.0"),
        ("\u{669}e\u{662}", "900.0"),
        ("\u{661}_\u{660}\u{660}\u{660}", "1000.0"),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (raw, requested)) in (2..).zip(rows) {
        let probe = Probe::call(id, wait, json!({"timeout": raw}));
        let (answer, passes, seen, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((raw, answer, passes.len(), seen, relayed));
        let capped = format!(
            "{{\n  \"output\": \"done\",\n  \"_mcp_metadata\": {{\n    \"requested_timeout_seconds\": {requested},\n    \"effective_timeout_seconds\": 300.0,\n    \"wait_timeout_capped_by_mcp_wrapper\": true\n  }}\n}}"
        );
        wanted.push((
            raw,
            native(id, &capped, false),
            1,
            vec![dispatched(wait, json!({"timeout": 300.0}))],
            0,
        ));
    }
    assert_eq!(observed, wanted);
}

/// A stalled wait whose timeout is written in Unicode decimal digits, with a sign, a
/// decimal point, an exponent or surrounding Unicode whitespace, is guarded for the value
/// Python's `float()` reads plus the wrapper's grace, and dispatched unchanged
/// (wait_tools.py:131-147, 187-202). The request does no socket I/O, so the clock is paused.
#[tokio::test(start_paused = true)]
async fn a_stalled_wait_with_a_unicode_digit_timeout_is_guarded_for_that_timeout() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let peer = PEER.parse().expect("a fixture peer");
    let rows = [
        ("\u{665}", "5.0", 10_000),
        ("\u{ff15}", "5.0", 10_000),
        ("1\u{660}", "10.0", 15_000),
        ("+\u{665}", "5.0", 10_000),
        ("\u{660}.\u{665}", "0.5", 5_500),
        ("\u{665}e-\u{661}", "0.5", 5_500),
        ("\u{2003}\u{665}\u{2003}", "5.0", 10_000),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, (raw, timeout, millis)) in (2..).zip(rows) {
        let arguments = json!({"timeout": raw, "stall": true});
        let probe = Probe::call(id, wait, arguments.clone());
        gateway.ensure_entry(api_key_owner("key-1"));
        let started = tokio::time::Instant::now();
        // Every row's guard ends well before this bound; an unguarded call never answers.
        let answered = tokio::time::timeout(
            Duration::from_secs(60),
            door.handle(probe.build(), peer, false),
        )
        .await
        .ok();
        let elapsed = started.elapsed();
        let answer = match answered {
            Some(response) => {
                let body = response.into_body().collect().await.expect("SSE body");
                let text = String::from_utf8(body.to_bytes().to_vec()).expect("UTF-8 SSE");
                Some((elapsed, text))
            }
            None => None,
        };
        observed.push((raw, answer, take(&gateway.dispatched)));
        let timed_out = format!(
            "{{\n  \"completed\": false,\n  \"timeout_seconds\": {timeout},\n  \"effective_timeout_seconds\": {timeout},\n  \"mcp_wrapper_timeout\": true,\n  \"background_call_continues\": true,\n  \"tool_name\": \"{wait}\"\n}}"
        );
        wanted.push((
            raw,
            Some((Duration::from_millis(millis), native(id, &timed_out, false))),
            vec![dispatched(wait, arguments)],
        ));
    }
    assert_eq!(observed, wanted);
}

/// A superscript digit, a vulgar fraction or a Roman numeral is numeric but not a decimal
/// digit, and doubled underscores sit between no two digits, so Python's `float()` refuses
/// each text: the wait is neither refused nor capped, and is dispatched unchanged
/// (stdio_proxy.py:542-545, wait_tools.py:143-147).
#[tokio::test]
async fn a_wait_timeout_pythons_float_refuses_is_dispatched_unchanged() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let wait = wait_tool();
    let done = "{\n  \"output\": \"done\"\n}";
    let rows = [
        "\u{b2}",
        "\u{bd}",
        "\u{2153}",
        "\u{216b}",
        "\u{2167}",
        "\u{661}__\u{660}",
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, raw) in (2..).zip(rows) {
        let probe = Probe::call(id, wait, json!({"timeout": raw}));
        let (answer, passes, seen, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((raw, answer, passes.len(), seen, relayed));
        wanted.push((
            raw,
            native(id, done, false),
            1,
            vec![dispatched(wait, json!({"timeout": raw}))],
            0,
        ));
    }
    assert_eq!(observed, wanted);
}

/// Whether `log` holds an entry within five seconds.
async fn filled<T>(log: &Shared<Vec<T>>) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while log.lock().expect("a fixture log").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// A Native call whose connection drops while its handler runs still finishes, with or
/// without the wait guard: the post-dispatch hook sees the handler's own result.
#[tokio::test]
async fn a_native_call_outlives_its_dropped_connection() {
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (tool, arguments) in [
        ("native_stall", json!({})),
        (wait_tool(), json!({"stall": true, "timeout": 120})),
    ] {
        let gateway = Gateway::new().await;
        gateway.ensure_entry(api_key_owner("key-1"));
        let door = gateway.door(GatewayMount::Native, "key-1");
        let probe = Probe::call(2, tool, arguments);
        let request = tokio::spawn(async move { send(&door, &probe).await });
        let started = filled(&gateway.dispatched).await;
        request.abort();
        let dropped = request.await.is_err_and(|error| error.is_cancelled());
        gateway.release.notify_one();
        filled(&gateway.hooked).await;
        observed.push((
            started,
            dropped,
            take(&gateway.hooked),
            take(&gateway.hook_results),
        ));
        wanted.push((
            true,
            true,
            vec![tool.to_owned()],
            vec![json!({"released": true})],
        ));
    }
    assert_eq!(observed, wanted);
}

#[tokio::test]
async fn native_transport_delete_ends_a_streamed_call_before_its_result() {
    let gateway = Gateway::with_transport(&[], McpTransport::Native).await;
    let door = Arc::new(gateway.door(GatewayMount::Native, "key-1"));
    let open = Probe::post(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": PROTOCOL, "capabilities": {},
                   "clientInfo": {"name": "fixture", "version": "1"}}
    }))
    .without("mcp-session-id");
    let opened = send(&door, &open).await;
    assert_eq!(opened.status, 200, "open the workerless transport");
    let id = opened
        .headers
        .iter()
        .find_map(|(header, value)| (header == "mcp-session-id").then_some(value.as_str()))
        .expect("issued transport ID");
    let initialized = Probe::post(&json!({
        "jsonrpc": "2.0", "method": "notifications/initialized"
    }))
    .set("mcp-session-id", id);
    assert_eq!(send(&door, &initialized).await.status, 202);

    let probe = Probe::call(2, "native_stall", json!({})).set("mcp-session-id", id);
    let request = tokio::spawn({
        let door = Arc::clone(&door);
        async move { send(&door, &probe).await }
    });
    assert!(
        filled(&gateway.dispatched).await,
        "the stalled handler started"
    );
    let delete = Probe::post(&Value::Null)
        .raw(b"")
        .method(Method::DELETE)
        .set("mcp-session-id", id);
    assert_eq!(send(&door, &delete).await.status, 200);
    let ended = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("DELETE ends the POST before the handler is released")
        .expect("request task completes");
    assert_eq!(ended.status, 200);
    assert!(!ended.body.lines().any(|line| line.starts_with("data:")));
    gateway.release.notify_one();
    let after = Probe::post(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
        .set("mcp-session-id", id);
    assert_eq!(send(&door, &after).await.status, 404);
    assert_eq!(take(&gateway.relayed).len(), 0);
}

#[tokio::test]
async fn a_panicking_tool_gets_pythons_wrapper_answer_with_or_without_the_wait_guard() {
    let gateway = Gateway::new().await;
    gateway.ensure_entry(api_key_owner("key-1"));
    let tests = [
        Probe::call(2, "native_panic", json!({})),
        Probe::call(3, wait_tool(), json!({"panic": true, "timeout": 1})),
    ];
    let mut answers = Vec::new();
    for probe in tests {
        let door = gateway.door(GatewayMount::Native, "key-1");
        answers.push(
            tokio::spawn(async move { send(&door, &probe).await.body })
                .await
                .ok(),
        );
    }
    assert_eq!(
        answers,
        [
            Some(native(2, "Error: fixture raises", true)),
            Some(native(3, "Error: fixture raises", true)),
        ]
    );
}

#[tokio::test]
async fn a_panicking_tool_answers_the_error_code_pythons_classifier_gives_its_message() {
    let gateway = Gateway::new().await;
    gateway.ensure_entry(api_key_owner("key-1"));
    // Python answers a raised tool error with classify_error's code for its message
    // (tool_execution.py:743-763, argument_validation.py:225-248), checked in this order:
    // "server" with "not found" or "not configured", "tool" with "not found", an argument
    // keyword (argument_validation.py:202-222), then a connection keyword, else
    // EXECUTION_ERROR. An argument error also gets the schema guidance
    // (tool_execution.py:767-783, schema_guidance.py:68-96).
    let rows = [
        ("fixture backend connection refused", "CONNECTION_ERROR"),
        ("Circuit open on the fixture backend", "CONNECTION_ERROR"),
        ("fixture timeout, backend unreachable", "CONNECTION_ERROR"),
        ("fixture rejects the missing value", "INVALID_ARGUMENTS"),
        ("connection parameter refused", "INVALID_ARGUMENTS"),
        ("fixture tool not found", "TOOL_NOT_FOUND"),
        ("fixture server not found", "SERVER_NOT_FOUND"),
        ("fixture server not configured", "SERVER_NOT_CONFIGURED"),
        ("fixture raises", "EXECUTION_ERROR"),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (id, (message, code)) in (2..).zip(rows) {
        let door = gateway.door(GatewayMount::Native, "key-1");
        let probe = Probe::call(id, "native_panic", json!({"message": message}));
        let answered = tokio::spawn(async move { send(&door, &probe).await.status })
            .await
            .ok();
        let mut result = take(&gateway.hook_results).pop().unwrap_or(Value::Null);
        let schema = result
            .as_object_mut()
            .and_then(|map| map.remove("schema"))
            .is_some_and(|schema| schema.is_object());
        observed.push((message, answered, result, schema));
        let mut want = json!({
            "success": false,
            "error": message,
            "error_code": code,
            "server_name": SERVER,
            "tool_name": "native_panic",
            "fallback_suggestions": [],
        });
        let guided = code == "INVALID_ARGUMENTS";
        if guided {
            want["validation_errors"] = json!([message]);
            want["hint"] = json!("Review the schema for the accepted arguments.");
        }
        expected.push((message, Some(200), want, guided));
    }
    assert_eq!(observed, expected);
}

#[test]
fn direct_mcp_discovery_calls_follow_the_family_selector() -> anyhow::Result<()> {
    // The in-process front door and discovery futures share the test thread's stack.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(check_direct_mcp_discovery_family_selector)?
        .join()
        .expect("the discovery fixture thread did not panic")
}

fn check_direct_mcp_discovery_family_selector() -> anyhow::Result<()> {
    use crate::common::rest_fixture::Hub;
    use crate::mcp_rest::discovery::discovery_vectors::{
        LOCAL, POINT, Vectors, catalog, checkout, hit,
    };
    use gobby_core::bootstrap::RouteBackend;

    let hub = Hub::start();
    let project = checkout(CALLER_PROJECT)?;
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let vectors = Vectors::new(vec![hit(POINT, LOCAL, "shared", "inspect", 0.81234)]).await?;
        let (epoch, extensions) = vectors.context_parts(&hub).await?;
        let gateway =
            Gateway::with_context(&[], Some(Arc::clone(&hub.pool)), epoch, extensions).await;
        assert!(gateway.ensure_entry(api_key_owner("key-1")));
        let routes = BTreeMap::from([("mcp_discovery".to_owned(), RouteBackend::Native)]);
        let active = gateway.door_with_routes(GatewayMount::Native, "key-1", None, &routes);
        let dormant = gateway.door(GatewayMount::Native, "key-1");

        // The input strings come from the stdio wrapper corpus. The replies
        // come from the synthetic HTTP discovery fixture, with semantic mode
        // chosen to exercise recommendations without a live model.
        let recommendations = json!([{
            "server": "shared", "tool": "inspect",
            "reason": "Inspect a project", "similarity": 0.8123
        }]);
        let cases = [
            (
                "search_tools",
                json!({"query": "create a task", "cwd": project.path()}),
                json!({
                    "success": true, "query": "create a task", "total_results": 1,
                    "results": [{
                        "tool_id": POINT, "server_name": "shared", "tool_name": "inspect",
                        "description": "Inspect a project", "similarity": 0.8123
                    }]
                }),
            ),
            (
                "recommend_tools",
                json!({
                    "task_description": "fix the login bug",
                    "cwd": project.path(), "search_mode": "semantic"
                }),
                json!({
                    "success": true, "task": "fix the login bug", "search_mode": "semantic",
                    "recommendation": recommendations, "recommendations": recommendations,
                    "total_results": 1
                }),
            ),
            (
                "search_tools",
                json!({"query": 42, "cwd": project.path()}),
                json!({"success": false, "error": "Required field: query"}),
            ),
            (
                "recommend_tools",
                json!({"task_description": 42, "cwd": project.path()}),
                json!({"success": false, "error": "Required field: task_description"}),
            ),
        ];
        for (id, (tool, arguments, payload)) in (2..).zip(cases) {
            let probe = Probe::post(&json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}
            }));
            let answer = send(&active, &probe).await;
            assert_eq!(answer.status, 200, "{tool} native case {id}");
            assert_eq!(answer.headers, native_headers(), "{tool} native case {id}");
            let data = answer
                .body
                .strip_prefix("event: message\r\ndata: ")
                .and_then(|body| body.strip_suffix("\r\n\r\n"))
                .expect("a single MCP message event");
            let mut message: Value = serde_json::from_str(data)?;
            let text = &mut message["result"]["content"][0]["text"];
            *text = serde_json::from_str(text.as_str().expect("MCP text content"))?;
            assert_eq!(
                message,
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{"type": "text", "text": payload}],
                        "isError": false,
                        "structuredContent": payload
                    }
                }),
                "{tool} native case {id}"
            );
            assert!(take(&gateway.relayed).is_empty(), "{tool} native case {id}");

            let relayed = send(&dormant, &probe).await;
            assert_eq!(relayed.status, 200, "{tool} proxy case {id}");
            assert_eq!(relayed.body, probe.relayed(), "{tool} proxy case {id}");
            assert_eq!(
                take(&gateway.relayed),
                vec![Relayed {
                    method: Method::POST,
                    target: "/mcp".into(),
                    body: Bytes::copy_from_slice(&probe.body),
                }],
                "{tool} proxy case {id}"
            );
        }
        assert_eq!(vectors.searches.lock().expect("observed searches").len(), 2);
        Ok(())
    })
}

#[test]
fn discovery_fallback_is_scoped_and_runs_only_after_a_tool_failure() -> anyhow::Result<()> {
    use crate::common::rest_fixture::Hub;
    use crate::mcp_rest::discovery::discovery_vectors::{
        FOREIGN, LOCAL, POINT, Vectors, catalog, hit,
    };
    use gobby_core::bootstrap::RouteBackend;

    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        hub.pool
            .get()
            .await?
            .execute(
                "INSERT INTO tool_metrics
                    (id, project_id, server_name, tool_name, call_count, success_count, failure_count)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'shared', 'inspect', 10, 10, 0),
                        (gen_random_uuid(), $1::text::uuid, 'shared', 'less_reliable', 10, 0, 10)",
                &[&CALLER_PROJECT],
            )
            .await?;
        let vectors = Vectors::new(vec![
            hit(FOREIGN, FOREIGN, "private", "foreign_tool", 0.99),
            hit(LOCAL, LOCAL, "shared", "less_reliable", 0.9),
            hit(POINT, LOCAL, "shared", "inspect", 0.8),
        ])
        .await?;
        let (epoch, extensions) = vectors.context_parts(&hub).await?;
        let gateway =
            Gateway::with_context(&[], Some(Arc::clone(&hub.pool)), epoch, extensions).await;
        gateway.ensure_entry(api_key_owner("key-1"));
        let dormant = gateway.door(GatewayMount::Native, "key-1");
        let dormant_failure = Probe::call(
            2,
            "native_panic",
            json!({"message": "fixture execution refused"}),
        );
        assert_eq!(send(&dormant, &dormant_failure).await.status, 200);
        assert_eq!(
            take(&gateway.hook_results)[0]["fallback_suggestions"],
            json!([])
        );
        assert_eq!(vectors.searches.lock().expect("observed searches").len(), 0);

        let routes = BTreeMap::from([("mcp_discovery".to_owned(), RouteBackend::Native)]);
        let door = gateway.door_with_routes(GatewayMount::Native, "key-1", None, &routes);
        let private_error = "synthetic-private-error-sentinel";
        let failure = Probe::call(
            3,
            "native_panic",
            json!({"message": private_error}),
        );

        assert_eq!(send(&door, &failure).await.status, 200);
        let captured = take(&gateway.hook_results);
        assert_eq!(captured.len(), 1);
        let result = &captured[0];
        assert_eq!(result["error"], private_error);
        {
            let embeddings = vectors.embeddings.lock().expect("observed embeddings");
            assert_eq!(embeddings.len(), 1);
            assert!(embeddings[0]["input"].to_string().contains("native_panic"));
            assert!(!embeddings[0].to_string().contains(private_error));
        }
        let alternatives = result["fallback_suggestions"]
            .as_array()
            .expect("fallback suggestions");
        assert_eq!(alternatives.len(), 2);
        assert_eq!(alternatives[0]["server_name"], "shared");
        assert_eq!(alternatives[0]["tool_name"], "inspect");
        assert_eq!(alternatives[0]["success_rate"], 1.0);
        assert_eq!(alternatives[0]["score"], 0.86);
        assert_eq!(alternatives[1]["tool_name"], "less_reliable");
        assert_eq!(alternatives[1]["success_rate"], 0.0);
        assert_eq!(alternatives[1]["score"], 0.63);

        *gateway.policy.decide.lock().expect("fixture policy") = Decide::Deny;
        let refused = Probe::call(4, "native_panic", json!({"message": "tool should not run"}));
        assert_eq!(send(&door, &refused).await.status, 200);
        assert_eq!(vectors.searches.lock().expect("observed searches").len(), 1);
        Ok(())
    })
}

#[test]
fn discovery_failure_suggestions_obey_configured_deadline_and_skip_ambiguous_calls()
-> anyhow::Result<()> {
    use crate::common::rest_fixture::Hub;
    use crate::mcp_rest::discovery::discovery_vectors::{LOCAL, POINT, Vectors, catalog, hit};
    use gobby_core::bootstrap::RouteBackend;

    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let vectors = Vectors::with_search_delay(
            vec![hit(POINT, LOCAL, "shared", "inspect", 0.8)],
            Duration::from_secs(2),
        )
        .await?;
        let (epoch, extensions) = vectors.context_parts(&hub).await?;
        let routes = BTreeMap::from([("mcp_discovery".to_owned(), RouteBackend::Native)]);

        for timeout_ms in [None, Some(1_000)] {
            let mut epoch = epoch.clone();
            if let Some(timeout_ms) = timeout_ms {
                Arc::make_mut(&mut epoch.active_values).insert(
                    "mcp_discovery.failure_suggestion_timeout_ms".into(),
                    json!(timeout_ms),
                );
            }
            let gateway =
                Gateway::with_context(&[], Some(Arc::clone(&hub.pool)), epoch, extensions.clone())
                    .await;
            gateway.ensure_entry(api_key_owner("key-1"));
            let door = gateway.door_with_routes(GatewayMount::Native, "key-1", None, &routes);
            let searches_before = vectors.searches.lock().expect("observed searches").len();
            let ambiguous =
                Probe::call(2, "native_failing", json!({"marker": "ambiguous-dispatch"}));
            let answer = send(&door, &ambiguous).await;
            assert_eq!(answer.status, 200);
            let observed = take(&gateway.hook_results);
            assert_eq!(
                observed.len(),
                1,
                "ambiguous fixture response: {:?}",
                answer.body
            );
            assert_eq!(observed[0]["error_code"], "DISPATCH_UNKNOWN");
            assert_eq!(observed[0]["fallback_suggestions"], json!([]));
            assert_eq!(
                vectors.searches.lock().expect("observed searches").len(),
                searches_before
            );

            let failure = Probe::call(3, "native_failing", json!({}));
            assert_eq!(send(&door, &failure).await.status, 200);
            assert_eq!(
                vectors.searches.lock().expect("observed searches").len(),
                searches_before + 1,
                "an ordinary failure must attempt the vector lookup"
            );
            let observed = take(&gateway.hook_results);
            assert_eq!(
                observed.len(),
                1,
                "ordinary fixture failure must reach the hook"
            );
            assert_eq!(observed[0]["error_code"], "FIXTURE_FAILED");
            let suggestions = observed[0]["fallback_suggestions"]
                .as_array()
                .expect("failed calls carry a suggestion array");
            if timeout_ms.is_some() {
                assert!(
                    suggestions.is_empty(),
                    "the configured deadline must omit slow suggestions"
                );
            } else {
                assert_eq!(suggestions.len(), 1);
                assert_eq!(suggestions[0]["tool_name"], "inspect");
            }
        }
        Ok(())
    })
}

// The cancel boundary on the native mount.

/// The cancel route.
const CANCEL: &str = "/api/mcp/tools/cancel";

/// A cancel of `call-1` on the cancel route, from an API key.
fn cancel_probe() -> Probe {
    Probe::post(&json!({"call_id": "call-1"}))
        .target(CANCEL)
        .without("mcp-session-id")
        .without("mcp-protocol-version")
}

/// Python's answer to a wrapper call whose caller session does not resolve: FastAPI's
/// rendering of the 409 HTTPException raised at request_context.py:49-58, with no terminal
/// context header seen.
const SESSION_REQUIRED: &str = "{\"detail\":{\"success\":false,\"error_code\":\"SESSION_REQUIRED\",\"error\":\"Wrapper caller session could not be resolved\",\"terminal_context_seen\":false}}";

/// The status, content type and body of an answer.
fn verdict(answer: &Answer) -> (u16, Option<String>, String) {
    let content_type = answer
        .headers
        .iter()
        .find(|(name, _)| name == "content-type")
        .map(|(_, value)| value.clone());
    (answer.status, content_type, answer.body.clone())
}

/// The 409 an unbound cancel answers on the native mount, with nothing relayed.
fn session_required() -> ((u16, Option<String>, String), usize) {
    (
        (
            409,
            Some("application/json".to_owned()),
            SESSION_REQUIRED.to_owned(),
        ),
        0,
    )
}

/// An API key and break-glass carry no bound session, so a cancel from either has no
/// namespace and answers 409 on the native mount, without reaching Python.
#[tokio::test]
async fn a_cancel_from_a_caller_with_no_bound_session_answers_409_session_required() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let rows = [
        ("api key", cancel_probe()),
        (
            "break-glass",
            cancel_probe()
                .without("authorization")
                .set("x-gobby-break-glass", BREAK_GLASS),
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, probe) in rows {
        let answer = send(&door, &probe).await;
        observed.push((label, (verdict(&answer), gateway.effects().relayed)));
        expected.push((label, session_required()));
    }
    assert_eq!(observed, expected);
}

/// A class A cookie carries no bound session either, so its cancel answers 409. The class A
/// session lives in a run database on the test hub.
#[test]
fn a_cancel_from_a_class_a_cookie_answers_409_session_required() {
    // A fixed fixture value with no secret in it.
    let token = "class-a-cancel-fixture-".repeat(3);
    let run = class_a_database(&token);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-intercept-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
        let gateway = Gateway::new().await;
        let door = gateway.door_with(GatewayMount::Native, "key-1", Some(verifier));
        let probe = cancel_probe()
            .without("authorization")
            .set("cookie", &format!("gobby_session={token}"));
        let answer = send(&door, &probe).await;
        assert_eq!(
            (verdict(&answer), gateway.effects().relayed),
            session_required()
        );
    });
}

/// No class admitted on `/mcp` carries a bound session, so an `/mcp` call has no cancel
/// namespace: a tombstone for its call id in the namespace of the very session it resolves
/// to, left by a cancel that answers true because the id is unknown there, leaves it
/// dispatched, a reused call id is dispatched again, and the tombstone stays live in its own
/// namespace.
#[tokio::test]
async fn an_mcp_call_has_no_cancel_namespace() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    gateway.ensure_entry(api_key_owner("key-1"));
    let registry = gateway
        .context
        .extension::<NativeRuntime>()
        .and_then(|runtime| runtime.cancel().cloned());
    let namespace = Scope::new(CALLER_SESSION);
    let tombstoned = registry
        .as_ref()
        .map(|registry| registry.cancel(&namespace, "call-1"));
    let first = Probe::call(2, "native_echo", json!({})).set("x-gobby-call-id", "call-1");
    let second = Probe::call(3, "native_echo", json!({})).set("x-gobby-call-id", "call-1");
    let answers = (
        send(&door, &first).await.body,
        send(&door, &second).await.body,
    );
    let effects = gateway.effects();
    let still_live = registry
        .as_ref()
        .map(|registry| registry.admit(Some(&namespace), Some("call-1")).map(drop));
    assert_eq!(
        (tombstoned, answers, effects, still_live),
        (
            Some(true),
            (native(2, ECHO_TEXT, false), native(3, ECHO_TEXT, false)),
            Effects {
                probes: 2,
                passes: 2,
                dispatched: 2,
                relayed: 0
            },
            Some(Err(Refused::Cancelled)),
        )
    );
}

/// A `call_tool` naming an alias of a Native tool's server is served natively under the
/// alias's target, and the policy pass sees the target, as Python's proxy pass does: the
/// tool is dispatched once and nothing is relayed. A call naming the proxy namespace is
/// relayed whole, though one Native server owns the tool, so Python's owner lookup decides
/// it (coordinator ruling 7932fd04).
#[tokio::test]
async fn an_aliased_call_is_served_natively_under_its_target_and_the_namespace_relays() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let given = json!({"a": 1});
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (id, server) in (2..).zip([SERVER_ALIAS, PROXY_NAMESPACE]) {
        let probe = Probe::post(&call_tool(
            id,
            json!({"server_name": server, "tool_name": "native_echo", "arguments": given, "session_id": CALLER_REF}),
        ));
        let (body, passes, calls, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((server, body, passes, calls, relayed));
        wanted.push(if server == PROXY_NAMESPACE {
            (server, probe.relayed(), vec![], vec![], 1)
        } else {
            (
                server,
                native(id, ECHO_TEXT, false),
                vec![(
                    caller(),
                    CanonicalCall {
                        server: SERVER.into(),
                        tool: "native_echo".into(),
                        arguments: object(given.clone()),
                    },
                )],
                vec![dispatched("native_echo", given.clone())],
                0,
            )
        });
    }
    assert_eq!(observed, wanted);
}

#[path = "mcp_intercept/variable_doors.rs"]
mod variable_doors;
