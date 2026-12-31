//! The REST tool routes' fixture: a real front door over a scripted worker and a stand-in for
//! Python that serves both the compatibility endpoint and Python's own routes.
//!
//! The native mount's gateway is built from the production constructors: the preflight as the
//! Native policy, the resolving preflight and the endpoint client as the Proxy backend, and
//! completion over the isolated test hub. A Native fixture server is compiled Native; a Proxy
//! fixture server has no entry, so its tools are Proxy.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::{
    AgentClaims, DispatchAuthority, InProcessDispatch, InProcessDispatchError, InternalCall,
    InternalCallError, OutboundRequest,
};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{
    RegisteredTool, ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{
    AgentAuthority, AuthorityUnavailable, HubAgentAuthority,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, Retire};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::caller_sessions::HubCallerSessions;
use gobby_daemon::mcp::compat_client::{COMPAT_CALL_PATH, CompatClient};
use gobby_daemon::mcp::dispatch::PreDispatch;
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{Preflight, WorkerHandle};
use gobby_daemon::mcp::registry_hook::{NativeToolsSlot, fill_native_tools};
use gobby_daemon::mcp::resolve::AliasTable;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::session::OwnerKey;
use gobby_daemon::mcp::surface::{GatewayMount, McpTransport};
use gobby_daemon::mcp::{serve_completion, serve_proxy};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::common::fixture_args::fixture_args;
use crate::fixture_database::migrated_database;
use crate::mcp_intercept::{
    CALLER_PROJECT, CALLER_SESSION, FixedKey, SESSION, api_key_owner, auth, json_response,
};
use crate::mcp_mount::CLASS_A_USER;
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// The Native fixture server and the Proxy fixture server, which has no entry.
pub(crate) const NATIVE: &str = "fixture-rest-native";
pub(crate) const REMOTE: &str = "fixture-rest-remote";
/// A synthetic alias of [`NATIVE`] in the fixture's alias table.
pub(crate) const NATIVE_ALIAS: &str = "fixture-rest-native-alias";
/// Python's brief of each Native fixture tool: its one-sentence description.
pub(crate) const NATIVE_BRIEF: &str = "A REST fixture tool";
const KEY: &str = "fixture-rest-key";
/// The project the op and the endpoint answer as the dispatch project.
pub(crate) const DISPATCH_PROJECT: &str = "4b000000-0000-4000-8000-0000000000cc";
/// A project only the endpoint names.
pub(crate) const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-0000000000ee";
/// The session an agent bearer is bound to.
pub(crate) const AGENT_SESSION: &str = "4b000000-0000-4000-8000-0000000000ab";
/// The machine the agent bearer names.
pub(crate) const AGENT_MACHINE: &str = "4c000000-0000-4000-8000-0000000000dd";
pub(crate) const TICKET: &str = "fixture-rest-ticket";
/// Characters in a large result: over the default offload threshold.
pub(crate) const LARGE: usize = 20_000;
pub(crate) const BREAK_GLASS: &str = "fixture-rest-break-glass";
pub(crate) const SIGNING_KEY: [u8; 32] = [13; 32];
const COMPAT_PREFIX: &str = "/api/internal/mcp-compat/";
const CONTEXT_PATH: &str = "/api/internal/mcp-compat/tools/context";
pub(crate) const MIB: usize = 1024 * 1024;

/// What one Native handler was given: its session, its project and its arguments.
pub(crate) type Handed = (Option<String>, Option<String>, Value);

/// Every fixture part writes one ordered log: op frames, context requests, endpoint calls,
/// relays to Python's routes and Native dispatches, and what each received.
#[derive(Default)]
pub(crate) struct Log {
    events: Mutex<Vec<String>>,
    ops: Mutex<Vec<Value>>,
    contexts: Mutex<Vec<Value>>,
    sends: Mutex<Vec<Value>>,
    relays: Mutex<Vec<(String, String, String)>>,
    handed: Mutex<Vec<Handed>>,
    intents: Mutex<Vec<Option<String>>>,
    /// The principal each Native handler was given.
    principals: Mutex<Vec<Option<String>>>,
    callers: Mutex<Vec<Option<ToolCaller>>>,
    /// Each server a native list observed, with the session it was observed for.
    listed: Mutex<Vec<(String, String)>>,
    pub(crate) leases: AtomicUsize,
    /// The bag's slot, filled as serve fills it: the table a nested call goes through.
    pub(crate) slot: NativeToolsSlot,
    /// The dispatch carrier each Native handler was given.
    carriers: Mutex<Vec<Option<DispatchAuthority>>>,
    /// The answer of each nested call the relay tool made.
    nested: Mutex<Vec<Result<Value, InProcessDispatchError>>>,
}

impl Log {
    fn note(&self, event: String) {
        self.events.lock().expect("the event log").push(event);
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.events.lock().expect("the event log").clone()
    }

    pub(crate) fn ops(&self) -> Vec<Value> {
        self.ops.lock().expect("the op log").clone()
    }

    pub(crate) fn contexts(&self) -> Vec<Value> {
        self.contexts.lock().expect("the context log").clone()
    }

    pub(crate) fn sends(&self) -> Vec<Value> {
        self.sends.lock().expect("the send log").clone()
    }

    pub(crate) fn relays(&self) -> Vec<(String, String, String)> {
        self.relays.lock().expect("the relay log").clone()
    }

    pub(crate) fn handed(&self) -> Vec<Handed> {
        self.handed.lock().expect("the handed log").clone()
    }

    pub(crate) fn listed(&self) -> Vec<(String, String)> {
        self.listed.lock().expect("the listed log").clone()
    }

    /// The intent each Native dispatch's tool context carried.
    pub(crate) fn intents(&self) -> Vec<Option<String>> {
        self.intents.lock().expect("the intent log").clone()
    }

    /// The principal each Native dispatch's tool context carried.
    pub(crate) fn principals(&self) -> Vec<Option<String>> {
        self.principals.lock().expect("the principal log").clone()
    }

    /// The carrier the `index`th Native handler was given.
    pub(crate) fn carrier(&self, index: usize) -> Option<DispatchAuthority> {
        self.carriers.lock().expect("the carrier log")[index].clone()
    }

    pub(crate) fn nested(&self) -> Vec<Result<Value, InProcessDispatchError>> {
        self.nested.lock().expect("the nested log").clone()
    }

    pub(crate) fn callers(&self) -> Vec<Option<ToolCaller>> {
        self.callers.lock().expect("the caller log").clone()
    }

    pub(crate) fn phases(&self) -> Vec<String> {
        self.ops()
            .iter()
            .map(|op| op["phase"].as_str().unwrap_or("").to_owned())
            .collect()
    }
}

// ---------------------------------------------------------------------------------------
// The scripted worker: each before phase answers the next scripted reply, after running the
// armed action if any; every after phase answers that it ran.

type Action = Box<dyn FnOnce() + Send>;

struct Scripted {
    log: Arc<Log>,
    before: Arc<Mutex<VecDeque<Value>>>,
    armed: Arc<Mutex<Option<Action>>>,
}

impl WorkerChannel for Scripted {
    async fn exchange(&mut self, bytes: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
        let request = frame["body"]["params"]["request"].clone();
        let phase = request["phase"].as_str().unwrap_or("").to_owned();
        self.log.note(format!("op {phase}"));
        self.log.ops.lock().expect("the op log").push(request);
        let result = if phase == "before" {
            if let Some(action) = self.armed.lock().expect("the armed action").take() {
                action();
            }
            self.before
                .lock()
                .expect("the script")
                .pop_front()
                .ok_or(ChannelError)?
        } else {
            json!({"after_ran": true, "after_error": null, "tracked": true, "refused": null})
        };
        Ok(json!({
            "protocol_version": 1,
            "generation": frame["generation"],
            "operation_id": frame["operation_id"],
            "result": result,
        })
        .to_string()
        .into_bytes())
    }
}

struct Worker {
    log: Arc<Log>,
    before: Arc<Mutex<VecDeque<Value>>>,
    armed: Arc<Mutex<Option<Action>>>,
}

impl Worker {
    fn generation(&self, number: u64) -> (ExchangeDriver, ExchangeClient<Scripted>) {
        let (retire, _retired): (mpsc::UnboundedSender<Retire>, _) = mpsc::unbounded_channel();
        ExchangeDriver::spawn(
            Scripted {
                log: Arc::clone(&self.log),
                before: Arc::clone(&self.before),
                armed: Arc::clone(&self.armed),
            },
            WorkerSession::new(number).expect("a nonzero generation"),
            retire,
        )
    }
}

// ---------------------------------------------------------------------------------------
// The stand-in for Python: the compatibility endpoint's context and call routes by script,
// and every other route answered as relayed.

/// What the endpoint's context route answers.
pub(crate) enum Ctx {
    /// The caller session, with the fixture's caller and dispatch projects.
    Session(Option<&'static str>),
    /// Python's own refusal, raised through the endpoint.
    Status(u16, Value),
    /// `status` and `body` as they stand, after `delay`.
    Raw(Duration, u16, Value),
}

/// What the endpoint's call route answers.
pub(crate) enum Ep {
    /// A dispatched dict result in the decided session, or the caller session when nothing
    /// was decided, and in this dispatch project.
    Echo(&'static str, Value),
    /// A dispatched MCP tool result.
    Tool(Value),
    /// `status` and `body` as they stand.
    Raw(u16, Value),
    /// A dispatched dict result in this dispatch project, answered after the delay.
    Late(Duration, Value),
}

#[derive(Default)]
struct Script {
    contexts: Mutex<VecDeque<Ctx>>,
    calls: Mutex<VecDeque<Ep>>,
    /// What the endpoint's other routes (list and schema) answer, in order.
    compat: Mutex<VecDeque<(u16, Value)>>,
    /// What Python's own routes answer, by method and target; any other answers as relayed.
    routes: Mutex<BTreeMap<String, (u16, Value)>>,
    /// How long Python's own routes wait before they answer.
    relay_delay: Mutex<Duration>,
}

fn dispatched(request: &Value, project: &str, result_type: &str, result: Value) -> Value {
    // A decided pair is dispatched in as it stands, a session-less one included.
    let session = match request.get("decided") {
        Some(decided) => decided["session_id"].clone(),
        None => json!(CALLER_SESSION),
    };
    json!({
        "compat": 1,
        "dispatched": true,
        "outcome_class": "executed",
        "server_name": request["server_name"],
        "tool_name": request["tool_name"],
        "arguments": request["arguments"],
        "effective_session_id": session,
        "project_id": project,
        "result_type": result_type,
        "result": result,
    })
}

fn answer(status: u16, body: &Value) -> hyper::Response<Full<Bytes>> {
    hyper::Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("a reply")
}

/// The stand-in's answer to one request: its status, its body, and how long it waits first.
fn reply(
    log: &Log,
    script: &Script,
    method: &Method,
    target: &str,
    body: &[u8],
) -> (u16, Value, Duration) {
    let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    // A compatibility request notes the inbound query it carries, if any.
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, format!("?{query}")),
        None => (target, String::new()),
    };
    if path == CONTEXT_PATH {
        log.note(format!("context{query}"));
        log.contexts.lock().expect("the context log").push(request);
        let step = script
            .contexts
            .lock()
            .expect("the context script")
            .pop_front();
        return match step.unwrap_or(Ctx::Session(Some(CALLER_SESSION))) {
            Ctx::Session(session) => (
                200,
                json!({
                    "compat": 1, "session_id": session, "project_id": CALLER_PROJECT,
                    "dispatch_project_id": DISPATCH_PROJECT,
                }),
                Duration::ZERO,
            ),
            Ctx::Status(status, body) => (status, body, Duration::ZERO),
            Ctx::Raw(delay, status, body) => (status, body, delay),
        };
    }
    if path == COMPAT_CALL_PATH {
        log.note(format!("endpoint{query}"));
        log.sends
            .lock()
            .expect("the send log")
            .push(request.clone());
        let step = script.calls.lock().expect("the call script").pop_front();
        let now = Duration::ZERO;
        return match step {
            Some(Ep::Echo(project, result)) => {
                (200, dispatched(&request, project, "dict", result), now)
            }
            Some(Ep::Tool(result)) => (
                200,
                dispatched(&request, DISPATCH_PROJECT, "call_tool_result", result),
                now,
            ),
            Some(Ep::Raw(status, body)) => (status, body, now),
            Some(Ep::Late(delay, result)) => (
                200,
                dispatched(&request, DISPATCH_PROJECT, "dict", result),
                delay,
            ),
            None => (500, json!({"error": "unscripted"}), now),
        };
    }
    if target.starts_with(COMPAT_PREFIX) {
        log.note(format!("compat {target}"));
        let step = script.compat.lock().expect("the compat script").pop_front();
        let (status, body) = step.unwrap_or((500, json!({"error": "unscripted"})));
        return (status, body, Duration::ZERO);
    }
    log.note(format!("relay {method} {target}"));
    log.relays.lock().expect("the relay log").push((
        method.to_string(),
        target.to_owned(),
        String::from_utf8_lossy(body).into_owned(),
    ));
    let routed = script
        .routes
        .lock()
        .expect("the route script")
        .get(&format!("{method} {target}"))
        .cloned();
    let (status, body) =
        routed.unwrap_or_else(|| (200, json!({"relayed": format!("{method} {target}")})));
    let delay = *script.relay_delay.lock().expect("the relay delay");
    (status, body, delay)
}

async fn python(log: Arc<Log>, script: Arc<Script>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the stand-in for Python");
    let address = listener.local_addr().expect("its address");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (log, script) = (Arc::clone(&log), Arc::clone(&script));
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let (log, script) = (Arc::clone(&log), Arc::clone(&script));
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|body| body.to_bytes())
                            .unwrap_or_default();
                        let target = parts.uri.to_string();
                        let (status, body, delay) =
                            reply(&log, &script, &parts.method, &target, &body);
                        tokio::time::sleep(delay).await;
                        Ok::<_, Infallible>(answer(status, &body))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    address
}

// ---------------------------------------------------------------------------------------
// The Native fixture tools.

/// The claim fixture's session is seeded active, so confirming its activity writes nothing.
struct AlreadyActive;

// The target-session tests also cover the coexistence path for caller context.
struct LegacyCallerSessions(HubCallerSessions);

impl CallerSessions for LegacyCallerSessions {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<gobby_daemon::mcp::dispatch::CallContext>> {
        self.0.resolve(inbound, reference, project)
    }
}

impl gobby_tasks::write::claims::SessionActivity for AlreadyActive {
    fn confirm(&self, _session: uuid::Uuid, _project: uuid::Uuid) -> BoxFut<'_, bool> {
        Box::pin(async { true })
    }
}

/// The Native fixture tools, with the extra tool among them when one is named.
struct Family(Arc<Log>, Extra);

/// The tool a fixture adds to the Native server, if any.
#[derive(Clone, Copy, PartialEq)]
enum Extra {
    None,
    ConfigWrite,
    Relay,
    TaskClaim,
    SessionArgument,
    Operator,
    OperatorCaller,
}

/// The four operator tools an operating fixture composes Native on `gobby-tasks-ops`.
pub(crate) const OPERATOR_TOOLS: [&str; 4] = [
    "doctor_tasks",
    "get_task_stats",
    "get_validation_history",
    "restore_tasks",
];

/// The synthetic configuration write a configuring fixture adds to the Native server.
pub(crate) const CONFIG_WRITE: &str = "config_write";

/// The relay tool a relaying fixture adds to the Native server.
pub(crate) const RELAY: &str = "relay_tool";

/// The read-only tool [`RELAY`] calls in process. In-process calls reach only read-only,
/// nested-callable tools.
pub(crate) const NESTED_READ: &str = "nested_read_tool";

/// A session-argument fixture's Native tool that takes any `session_id`.
pub(crate) const SESSION_TOOL: &str = "session_tool";
/// A session-argument fixture's Native tool whose argument check accepts only
/// [`UUID_TOOL_SESSION`] as its `session_id`.
pub(crate) const UUID_TOOL: &str = "uuid_tool";
pub(crate) const UUID_TOOL_SESSION: &str = "4e000000-0000-4000-8000-000000000c07";

fixture_args!(FixtureArgs { "a", "class", "machine_id", "user_id" });

impl Family {
    fn tool(
        log: &Arc<Log>,
        name: &'static str,
        answer: fn(&Value, Option<&str>) -> Value,
    ) -> ToolDefinition {
        let log = Arc::clone(log);
        ToolDefinition::new(
            name,
            "A REST fixture tool",
            move |context: ToolContext, FixtureArgs(arguments)| {
                log.note(format!("native {name}"));
                log.handed.lock().expect("the handed log").push((
                    context.session_id.clone(),
                    context.project_id.clone(),
                    arguments.clone(),
                ));
                log.intents
                    .lock()
                    .expect("the intent log")
                    .push(context.intent.clone());
                log.principals
                    .lock()
                    .expect("the principal log")
                    .push(context.principal.clone());
                log.callers
                    .lock()
                    .expect("the caller log")
                    .push(context.caller);
                log.carriers
                    .lock()
                    .expect("the carrier log")
                    .push(context.dispatch_authority);
                let result = answer(&arguments, context.principal.as_deref());
                async move { Ok(result) }
            },
        )
    }

    /// A tool publishing `schema` that logs what it was handed and echoes its arguments.
    fn schema_tool(log: &Arc<Log>, name: &'static str, schema: Value) -> ToolDefinition {
        let log = Arc::clone(log);
        ToolDefinition::from_input_schema(
            name,
            "A REST fixture tool",
            schema,
            move |context: ToolContext, arguments: Value| {
                log.note(format!("native {name}"));
                log.handed.lock().expect("the handed log").push((
                    context.session_id.clone(),
                    context.project_id.clone(),
                    arguments.clone(),
                ));
                async move { Ok(json!({"success": true, "echo": arguments})) }
            },
        )
    }

    /// The relay tool: logged as every Native tool is, it then calls [`NESTED_READ`] in process
    /// under the carrier it was given.
    fn relay(log: &Arc<Log>) -> ToolDefinition {
        let log = Arc::clone(log);
        ToolDefinition::new(
            RELAY,
            "A REST fixture tool",
            move |context: ToolContext, FixtureArgs(arguments)| {
                let log = Arc::clone(&log);
                log.note(format!("native {RELAY}"));
                log.handed.lock().expect("the handed log").push((
                    context.session_id.clone(),
                    context.project_id.clone(),
                    arguments,
                ));
                log.principals
                    .lock()
                    .expect("the principal log")
                    .push(context.principal.clone());
                log.callers
                    .lock()
                    .expect("the caller log")
                    .push(context.caller.clone());
                log.carriers
                    .lock()
                    .expect("the carrier log")
                    .push(context.dispatch_authority.clone());
                async move {
                    let nested = match &context.dispatch_authority {
                        Some(carrier) => {
                            let arguments = json!({"a": "nested"});
                            let Value::Object(arguments) = arguments else {
                                unreachable!("an object literal")
                            };
                            log.slot.call(NATIVE, NESTED_READ, arguments, carrier).await
                        }
                        None => Err(InProcessDispatchError::Unauthorized),
                    };
                    log.nested.lock().expect("the nested log").push(nested);
                    Ok(json!({"success": true, "relayed": true}))
                }
            },
        )
    }
}

/// A synthetic configuration write gated as ruling B1a gates the native one: it writes
/// only for the operator principal and otherwise answers the forbidden refusal Python's
/// configuration errors carry for a 403 (`src/gobby/config/values.py:96-109`).
fn config_write(principal: Option<&str>) -> Value {
    if principal == Some("operator") {
        json!({"success": true, "written": true})
    } else {
        json!({"error": {
            "code": "forbidden",
            "message": "Only the operator may modify daemon configuration",
            "path": [],
            "retryable": false,
        }})
    }
}

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            NATIVE,
            "Native REST fixture server",
            vec![
                Family::tool(
                    &self.0,
                    "native_tool",
                    |arguments, _| json!({"success": true, "echo": arguments}),
                ),
                Family::tool(
                    &self.0,
                    "large_tool",
                    |_, _| json!({"success": true, "text": "x".repeat(LARGE)}),
                ),
                Family::tool(
                    &self.0,
                    "failing_tool",
                    |_, _| json!({"success": false, "error": "fixture failure", "code": 7}),
                ),
            ]
            .into_iter()
            .chain(match self.1 {
                Extra::None | Extra::TaskClaim | Extra::Operator | Extra::OperatorCaller => {
                    Vec::new()
                }
                Extra::ConfigWrite => vec![Family::tool(&self.0, CONFIG_WRITE, |_, principal| {
                    config_write(principal)
                })],
                Extra::Relay => vec![
                    Family::relay(&self.0),
                    Family::tool(
                        &self.0,
                        NESTED_READ,
                        |arguments, _| json!({"success": true, "echo": arguments}),
                    )
                    .read_only(true),
                ],
                Extra::SessionArgument => vec![
                    Family::schema_tool(
                        &self.0,
                        SESSION_TOOL,
                        json!({"type": "object", "properties": {"session_id": {}, "a": {}}}),
                    ),
                    Family::schema_tool(
                        &self.0,
                        UUID_TOOL,
                        json!({"type": "object", "properties": {
                            "session_id": {"type": "string", "enum": [UUID_TOOL_SESSION]},
                        }}),
                    ),
                ],
            })
            .collect(),
        )
    }
}

struct CountingLeases(Arc<Log>);

impl LeaseStore for CountingLeases {
    fn append<'a>(
        &'a self,
        _session: &'a str,
        _entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.0.leases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn observe_server<'a>(
        &'a self,
        session: &'a str,
        server: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.0
                .listed
                .lock()
                .expect("the listed log")
                .push((session.to_owned(), server.to_owned()));
            Ok(())
        })
    }
}

/// An internal caller that answers every probe's `ping` with its result.
struct PingAnswered;

impl InternalCall for PingAnswered {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let bytes = outbound
                .body
                .collect()
                .await
                .map(|body| body.to_bytes())
                .unwrap_or_default();
            let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            Ok(json_response(
                200,
                &json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            ))
        })
    }
}

/// Hub state under which every agent capability is live.
pub(crate) struct EveryAgentLive;

impl AgentAuthority for EveryAgentLive {
    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

// ---------------------------------------------------------------------------------------
// The run database.

/// Seed live terminal sessions matching the fixture session bearer claims.
pub(crate) async fn seed_agent_sessions(pool: &Pool, sessions: &[&str]) -> anyhow::Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1::text::uuid, 'native-agent@example.test', 'Fixture', 'fixture')",
            &[&CLASS_A_USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&AGENT_MACHINE, &CLASS_A_USER],
        )
        .await?;
    for session in sessions {
        client
            .execute(
                "INSERT INTO sessions (id, machine_id, external_id, source, project_id, status, session_type)
                 VALUES ($1::text::uuid, $2::text::uuid, $1, 'codex', $3::text::uuid,
                         'active', 'terminal')",
                &[session, &AGENT_MACHINE, &CALLER_PROJECT],
            )
            .await?;
    }
    Ok(())
}

pub(crate) struct Hub {
    pub(crate) pool: Arc<Pool>,
    pub(crate) runtime: tokio::runtime::Runtime,
    pub(crate) run: RunDatabase,
}

impl Hub {
    pub(crate) fn start() -> Self {
        let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("DATABASE_URL names the isolated test hub");
        let run = migrated_database(&guard).expect("start a migrated run database");
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{CALLER_PROJECT}', 'fixture-caller'), \
                 ('{DISPATCH_PROJECT}', 'fixture-dispatch'), ('{OTHER_PROJECT}', 'fixture-other');"
            ))
            .expect("seed the fixture projects");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a tokio runtime");
        let pool = runtime.block_on(async {
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-mcp-rest-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("a run database pool")
        });
        Self {
            pool: Arc::new(pool),
            runtime,
            run,
        }
    }

    pub(crate) fn rows(&self, sql: &str) -> Vec<Vec<String>> {
        let mut client =
            connect_readwrite_without_grant(self.run.url()).expect("connect the run database");
        client
            .query(sql, &[])
            .expect("read the run database")
            .iter()
            .map(|row| (0..row.len()).map(|index| row.get(index)).collect())
            .collect()
    }

    /// Stores `value`, JSON-encoded, under config key `key`.
    pub(crate) fn configure(&self, key: &str, value: &Value) {
        let mut client =
            connect_readwrite_without_grant(self.run.url()).expect("connect the run database");
        client
            .execute(
                "INSERT INTO config_store (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&key, &value.to_string()],
            )
            .expect("store the config value");
    }

    /// Seeds user [`CLASS_A_USER`] with a live class A session for cookie `token`.
    pub(crate) fn class_a_session(&self, token: &str) {
        let mut client =
            connect_readwrite_without_grant(self.run.url()).expect("connect the run database");
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1::text::uuid, 'rest@example.test', 'Fixture', 'fixture')",
                &[&CLASS_A_USER],
            )
            .expect("insert the user");
        client
            .execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
                &[&CLASS_A_USER, &token_hash(token)],
            )
            .expect("insert the session row");
    }

    /// The `open_tool_errors` each session carries, by session.
    pub(crate) fn open_tool_errors(&self) -> Vec<Vec<String>> {
        self.rows(
            "SELECT session_id::text, (variables->'open_tool_errors')::text \
             FROM session_variables WHERE variables ? 'open_tool_errors' ORDER BY session_id",
        )
    }

    /// Every stored result: its project, server and tool.
    pub(crate) fn stored(&self) -> Vec<Vec<String>> {
        self.rows(
            "SELECT project_id::text, server_name, tool_name FROM tool_results ORDER BY created_at",
        )
    }
}

// ---------------------------------------------------------------------------------------
// The doors.

/// A Gobby home holding the agent bearers' signing key and the break-glass credential.
pub(crate) fn credential_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temporary gobby home");
    write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.path().join("break_glass"))
        .expect("create the credential file");
    file.write_all(BREAK_GLASS.as_bytes())
        .expect("write the credential file");
    home
}

/// An agent bearer bound to [`AGENT_SESSION`], signed with `key`.
pub(crate) fn agent_bearer(key: &[u8; 32]) -> String {
    let token = mint_agent_token(
        key,
        &AgentTokenClaims {
            session_id: AGENT_SESSION,
            project_id: CALLER_PROJECT,
            machine_id: AGENT_MACHINE,
            iat: 1_700_000_000,
            exp: 4_000_000_000,
            agent_run_id: None,
            managed_execution_id: None,
            kind: Some("session"),
        },
    );
    format!("Bearer {token}")
}

/// A front door over `python` under `mount`, or with no gateway at all for `None`, verifying
/// class A cookies with `cookies` when given.
pub(crate) fn door_over(
    python: SocketAddr,
    context: Option<gobby_core::family::FamilyContext>,
    mount: Option<GatewayMount>,
    home: &tempfile::TempDir,
    cookies: Option<Arc<SessionCookieVerifier>>,
) -> FrontDoor {
    door_with_state(state_over(python, context, home, cookies), mount)
}

fn state_over(
    python: SocketAddr,
    context: Option<gobby_core::family::FamilyContext>,
    home: &tempfile::TempDir,
    cookies: Option<Arc<SessionCookieVerifier>>,
) -> FrontDoorState {
    let base = FrontDoorState::new(python, BackendState::Down, auth(Arc::new(FixedKey(KEY))));
    let mut state = match context {
        Some(context) => FrontDoorState {
            context: Arc::new(context),
            ..base
        },
        None => base,
    }
    .with_credential_home(home.path().to_owned())
    .with_agent_authority(Arc::new(EveryAgentLive));
    if let Some(cookies) = cookies {
        state = state.with_session_cookies(cookies);
    }
    state
}

fn door_with_state(state: FrontDoorState, mount: Option<GatewayMount>) -> FrontDoor {
    let families = match mount {
        Some(mount) => mount.families(FAMILIES),
        None => FAMILIES.to_vec(),
    };
    let routes = RouteTable::new(&families, &BTreeMap::new(), &state);
    FrontDoor::new(state, routes)
}

/// Accepts any well-formed key as this one identity.
struct SeededKey(KeyIdentity);

impl KeyResolver for SeededKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move { Ok(Some(self.0.clone())) })
    }
}

pub(crate) struct Fixture {
    pub(crate) door: FrontDoor,
    pub(crate) state: FrontDoorState,
    /// Who holds the `/mcp` entry the fixture's API key opens.
    key_owner: OwnerKey,
    /// The stand-in for Python the door relays to.
    pub(crate) python: SocketAddr,
    pub(crate) log: Arc<Log>,
    worker: Worker,
    script: Arc<Script>,
    publish: watch::Sender<Option<ExchangeClient<Scripted>>>,
    drivers: Mutex<Vec<ExchangeDriver>>,
    _status: watch::Sender<BackendStatus>,
    _home: tempfile::TempDir,
}

impl Fixture {
    /// The native mount over the fixture tools, with the Proxy backend bound and the hub
    /// as the serve pool.
    pub(crate) async fn new(hub: &Hub) -> Self {
        Self::mounted(hub, GatewayMount::Native).await
    }

    pub(crate) async fn mounted(hub: &Hub, mount: GatewayMount) -> Self {
        Self::built(hub, mount, None, Extra::None).await
    }

    pub(crate) fn discovery_door(&self) -> FrontDoor {
        self.discovery_door_with_context(None)
    }

    pub(crate) fn discovery_door_with_context(
        &self,
        context: Option<gobby_core::family::FamilyContext>,
    ) -> FrontDoor {
        let state = state_over(self.python, context, &self._home, None);
        let families = GatewayMount::Native.families(FAMILIES);
        let backends = BTreeMap::from([("mcp_discovery".to_owned(), RouteBackend::Native)]);
        let routes = RouteTable::new(&families, &backends, &state);
        FrontDoor::new(state, routes)
    }

    /// The native mount with the endpoint client's `slack` over a call's tool timeout and
    /// `route` deadline scaled down from 5 s and 30 s.
    pub(crate) async fn scaled(hub: &Hub, slack: Duration, route: Duration) -> Self {
        Self::built(hub, GatewayMount::Native, Some((slack, route)), Extra::None).await
    }

    /// The native mount with [`CONFIG_WRITE`] compiled Native and class A cookies verified
    /// against the hub.
    pub(crate) async fn configuring(hub: &Hub) -> Self {
        Self::built(hub, GatewayMount::Native, None, Extra::ConfigWrite).await
    }

    pub(crate) async fn operator_caller(hub: &Hub) -> Self {
        Self::built(hub, GatewayMount::Native, None, Extra::OperatorCaller).await
    }

    pub(crate) async fn verified_agent_caller(hub: &Hub) -> Self {
        Self::verified_agent_caller_with_transport(hub, McpTransport::Proxy).await
    }

    pub(crate) async fn verified_agent_caller_with_transport(
        hub: &Hub,
        transport: McpTransport,
    ) -> Self {
        let mut fixture = Self::built_with_transport(
            hub,
            GatewayMount::Native,
            None,
            Extra::OperatorCaller,
            transport,
        )
        .await;
        fixture.state = fixture
            .state
            .clone()
            .with_agent_authority(Arc::new(HubAgentAuthority::new(Arc::clone(&hub.pool))));
        fixture.door = door_with_state(fixture.state.clone(), Some(GatewayMount::Native));
        fixture
    }

    /// The native mount with [`RELAY`] compiled Native.
    pub(crate) async fn relaying(hub: &Hub) -> Self {
        Self::built(hub, GatewayMount::Native, None, Extra::Relay).await
    }

    pub(crate) async fn claiming(hub: &Hub) -> Self {
        Self::built(hub, GatewayMount::Native, None, Extra::TaskClaim).await
    }

    /// The native mount with `operator_fragments` composed Native on `gobby-tasks-ops`.
    pub(crate) async fn operating(hub: &Hub) -> Self {
        Self::built(hub, GatewayMount::Native, None, Extra::Operator).await
    }

    /// The native mount with [`SESSION_TOOL`] and [`UUID_TOOL`] compiled Native, `/mcp`
    /// callers resolved against the hub, and every probe answered.
    pub(crate) async fn session_argument(hub: &Hub) -> Self {
        Self::built(hub, GatewayMount::Native, None, Extra::SessionArgument).await
    }

    /// The native mount with every tool `families` contribute to `server` compiled Native, and
    /// every probe answered. Its API key belongs to `user` on `machine`, both seeded by the caller.
    pub(crate) async fn serving(
        hub: &Hub,
        server: &'static str,
        families: Vec<Box<dyn ToolFamily>>,
        user: Uuid,
        machine: Uuid,
    ) -> Self {
        let added = Some((server, families));
        let mount = GatewayMount::Native;
        let mut fixture =
            Self::composed(hub, mount, None, Extra::None, added, McpTransport::Proxy).await;
        let key = KeyIdentity {
            user_id: user.to_string(),
            machine_id: machine.to_string(),
            key_id: KEY.into(),
        };
        fixture.key_owner = OwnerKey::ApiKey {
            user_id: key.user_id.clone(),
            machine_id: key.machine_id.clone(),
            key_id: key.key_id.clone(),
        };
        fixture.state.auth = auth(Arc::new(SeededKey(key)));
        fixture.door = door_with_state(fixture.state.clone(), Some(mount));
        fixture
    }

    /// Opens the `/mcp` entry [`SESSION`] for the fixture's API key: whether one is held.
    pub(crate) fn open_mcp_entry(&self) -> bool {
        self.open_mcp_entry_as(self.key_owner.clone())
    }

    pub(crate) fn open_operator_mcp_entry(&self, token: &str) -> bool {
        self.open_mcp_entry_as(OwnerKey::Browser {
            user_id: CLASS_A_USER.into(),
            cookie_session: token_hash(token),
        })
    }

    fn open_mcp_entry_as(&self, owner: OwnerKey) -> bool {
        let Some(sessions) = self
            .state
            .context
            .extension::<NativeRuntime>()
            .and_then(|runtime| runtime.sessions().cloned())
        else {
            return false;
        };
        if sessions.entry(SESSION).is_none() {
            let snapshot = sessions.snapshot();
            sessions.admit(SESSION, owner, &snapshot);
        }
        sessions.entry(SESSION).is_some()
    }

    async fn built(
        hub: &Hub,
        mount: GatewayMount,
        deadlines: Option<(Duration, Duration)>,
        extra: Extra,
    ) -> Self {
        Self::built_with_transport(hub, mount, deadlines, extra, McpTransport::Proxy).await
    }

    async fn built_with_transport(
        hub: &Hub,
        mount: GatewayMount,
        deadlines: Option<(Duration, Duration)>,
        extra: Extra,
        transport: McpTransport,
    ) -> Self {
        Self::composed(hub, mount, deadlines, extra, None, transport).await
    }

    async fn composed(
        hub: &Hub,
        mount: GatewayMount,
        deadlines: Option<(Duration, Duration)>,
        extra: Extra,
        added: Option<(&'static str, Vec<Box<dyn ToolFamily>>)>,
        transport: McpTransport,
    ) -> Self {
        let log = Arc::new(Log::default());
        let worker = Worker {
            log: Arc::clone(&log),
            before: Arc::default(),
            armed: Arc::default(),
        };
        let (driver, client) = worker.generation(7);
        let (publish, current) = watch::channel(Some(client));
        let mut families: Vec<Box<dyn ToolFamily>> =
            vec![Box::new(Family(Arc::clone(&log), extra))];
        if extra == Extra::TaskClaim {
            let pool = Pool::build(
                hub.run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-task-claim-fixture".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("the claim fixture pool")
            .with_fence(gobby_core::write_fence::WriteFence::new("claim-fixture", 1));
            families.extend(gobby_tasks::mcp::compose(
                gobby_tasks::mcp::claim_candidate_fragments(
                    Arc::new(pool),
                    AGENT_MACHINE.parse().expect("fixture machine UUID"),
                    None,
                    None,
                    Some(Arc::new(AlreadyActive)),
                ),
            ));
        }
        if extra == Extra::Operator {
            let pool = Pool::build(
                hub.run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-operator-fixture".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("the operator fixture pool")
            .with_fence(gobby_core::write_fence::WriteFence::new(
                "operator-fixture",
                1,
            ));
            families.extend(gobby_tasks::mcp::compose(
                gobby_tasks::mcp::operator_fragments(Arc::new(pool)),
            ));
        }
        let answers_probes =
            matches!(extra, Extra::SessionArgument | Extra::OperatorCaller) || added.is_some();
        let added_server = added.map(|(server, added)| {
            families.extend(added);
            server
        });
        let registry = ToolRegistry::new(families).expect("the fixture family composes");
        let added_tools: Vec<_> = added_server
            .into_iter()
            .flat_map(|server| {
                let key = move |tool: &RegisteredTool| ToolKey::new(server, tool.name());
                registry.tools(server).map(key)
            })
            .map(|key| (key, Backend::Native))
            .collect();
        let entries = [
            "native_tool",
            "large_tool",
            "failing_tool",
            CONFIG_WRITE,
            RELAY,
            NESTED_READ,
            SESSION_TOOL,
            UUID_TOOL,
        ]
        .into_iter()
        .filter(|tool| match *tool {
            CONFIG_WRITE => extra == Extra::ConfigWrite,
            RELAY | NESTED_READ => extra == Extra::Relay,
            SESSION_TOOL | UUID_TOOL => extra == Extra::SessionArgument,
            _ => true,
        })
        .map(|tool| (ToolKey::new(NATIVE, tool), Backend::Native))
        .chain(
            (extra == Extra::TaskClaim)
                .then_some((ToolKey::new("gobby-tasks", "claim_task"), Backend::Native)),
        )
        .chain(
            OPERATOR_TOOLS
                .into_iter()
                .filter(|_| extra == Extra::Operator)
                .map(|tool| {
                    let server = gobby_tasks::mcp::OPS_SERVER;
                    (ToolKey::new(server, tool), Backend::Native)
                }),
        )
        .chain(added_tools);
        let policy = Arc::new(Preflight::new(WorkerHandle::new(current.clone())));
        let table = BackendTable::new(entries, Some(policy as Arc<dyn PreDispatch>))
            .expect("Native entries build with the preflight bound")
            .with_aliases(
                AliasTable::new([(NATIVE_ALIAS.into(), NATIVE.into())])
                    .expect("a single-hop alias table"),
            );
        let script = Arc::new(Script::default());
        let address = python(Arc::clone(&log), Arc::clone(&script)).await;
        let secret = AuthState::new("compat-boot-secret".into(), None, Default::default())
            .expect("the endpoint client's auth");
        let client = CompatClient::new(
            InternalCaller::new(FrontDoorState::new(
                address,
                BackendState::Down,
                Arc::new(secret),
            )),
            64 * MIB,
            2,
        );
        let client = match deadlines {
            Some((slack, route)) => client.with_deadlines(slack, route),
            None => client,
        };
        let sessions: Arc<dyn CallerSessions> = match extra {
            Extra::OperatorCaller => Arc::new(HubCallerSessions::new(Arc::clone(&hub.pool))),
            _ if answers_probes => Arc::new(LegacyCallerSessions(HubCallerSessions::new(
                Arc::clone(&hub.pool),
            ))),
            _ => Arc::new(crate::mcp_intercept::FixtureSessions),
        };
        let tools = NativeTools::new(registry, table, sessions)
            .with_machine((extra == Extra::OperatorCaller).then(|| AGENT_MACHINE.to_owned()))
            .with_leases(Arc::new(Leases::new(Arc::new(CountingLeases(Arc::clone(
                &log,
            ))))))
            .with_post_dispatch(serve_completion(
                WorkerHandle::new(current.clone()),
                Arc::clone(&hub.pool),
            ))
            .with_proxy(serve_proxy(WorkerHandle::new(current), client));
        let mut extensions = Extensions::new();
        if transport == McpTransport::Native {
            extensions.insert(transport);
        }
        extensions.insert(tools);
        extensions.insert(log.slot.clone());
        if answers_probes {
            extensions.insert(Arc::new(PingAnswered) as Arc<dyn InternalCall>);
        }
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        handles.serve_pool = Some(Arc::clone(&hub.pool));
        let context = handles.install(extensions, mount, no_node_name()).await;
        fill_native_tools(&context);
        let home = credential_home();
        let cookies = match extra {
            Extra::ConfigWrite => Some(Arc::new(SessionCookieVerifier::new(Arc::clone(&hub.pool)))),
            Extra::OperatorCaller => {
                // Keep login verification working while the caller store pool is exhausted.
                let pool = Pool::build(
                    hub.run.url(),
                    PoolSettings {
                        max_size: 2,
                        application_name: "gobby-gdaemon-operator-cookie-fixture".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )
                .expect("the operator login pool");
                Some(Arc::new(SessionCookieVerifier::new(Arc::new(pool))))
            }
            _ => None,
        };
        let state = state_over(address, Some(context), &home, cookies);
        Self {
            door: door_with_state(state.clone(), Some(mount)),
            state,
            key_owner: api_key_owner(KEY),
            python: address,
            log,
            worker,
            script,
            publish,
            drivers: Mutex::new(vec![driver]),
            _status: status,
            _home: home,
        }
    }

    pub(crate) fn decide(&self, reply: Value) {
        self.worker
            .before
            .lock()
            .expect("the script")
            .push_back(reply);
    }

    pub(crate) fn context(&self, step: Ctx) {
        self.script
            .contexts
            .lock()
            .expect("the context script")
            .push_back(step);
    }

    /// Python's own route `METHOD target` answers `status` and `body`.
    pub(crate) fn route(&self, request: &str, status: u16, body: Value) {
        self.script
            .routes
            .lock()
            .expect("the route script")
            .insert(request.to_owned(), (status, body));
    }

    /// Python's own routes answer only after `delay`.
    pub(crate) fn relay_late(&self, delay: Duration) {
        *self.script.relay_delay.lock().expect("the relay delay") = delay;
    }

    pub(crate) fn endpoint(&self, step: Ep) {
        self.script
            .calls
            .lock()
            .expect("the call script")
            .push_back(step);
    }

    /// Publishes a new worker generation while the next before phase is answered.
    pub(crate) fn replace_while_deciding(&self) {
        let mut drivers = self.drivers.lock().expect("the drivers");
        let number = 7 + u64::try_from(drivers.len()).expect("a generation count");
        let (driver, replacement) = self.worker.generation(number);
        drivers.push(driver);
        drop(drivers);
        let publish = self.publish.clone();
        *self.worker.armed.lock().expect("the armed action") = Some(Box::new(move || {
            publish.send_replace(Some(replacement));
        }));
    }
}

/// An allow deciding `server:tool` with `arguments`, with `extra` keys merged in.
pub(crate) fn allow(server: &str, tool: &str, arguments: Value, extra: Value) -> Value {
    let mut reply = json!({
        "decision": "allow",
        "server_name": server,
        "tool_name": tool,
        "arguments": arguments,
        "effective_session_id": CALLER_SESSION,
        "project_id": CALLER_PROJECT,
        "dispatch_project_id": DISPATCH_PROJECT,
        "outcome_class": "allowed",
    });
    if let (Value::Object(reply), Value::Object(extra)) = (&mut reply, extra) {
        reply.extend(extra);
    }
    reply
}

pub(crate) fn ticketed(server: &str, tool: &str, arguments: Value) -> Value {
    allow(server, tool, arguments, json!({"ticket": TICKET}))
}
