//! Per-tool comparisons on the native gateway with an isolated compatibility endpoint.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method};
use axum::routing::get;
use axum::{Router, extract::State, response::Response, routing::post};
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest, py_strip};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{
    ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record, log_path};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::ExchangeDriver;
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::authority::EffectAuthority;
use gobby_daemon::mcp::cancel::{CallEntry, Registry, RestEntryCall, Scope, Upstream};
use gobby_daemon::mcp::compare::CompareBackend;
use gobby_daemon::mcp::compat_client::{COMPAT_CALL_PATH, CONNECT_TIMEOUT, CompatClient};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PostDispatch};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{Served, WorkerHandle};
use gobby_daemon::mcp::resolve::AliasTable;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::serve_proxy;
use gobby_daemon::mcp::surface::GatewayMount;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::unix::AsyncFd;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::mcp_intercept::{
    CALLER_PROJECT, CALLER_REF, CALLER_SESSION, FixedKey, Probe, SESSION, api_key_owner, auth,
    bearer_key, json_response, send,
};
use crate::mcp_rest::{AGENT_SESSION, EveryAgentLive, SIGNING_KEY, agent_bearer, credential_home};
use crate::mcp_rest_cancel::Park;
use crate::mcp_runtime::{ContextHandles, no_node_name};

const SERVER: &str = "fixture-compare";
/// An alias of [`SERVER`].
const ALIAS: &str = "fixture-compare-alias";
const KEY: &str = "fixture-compare-key";
const READ: &str = "read_sample";
const WRITE: &str = "write_sample";
const DEFAULT: &str = "default_sample";
/// A registered read-only tool with no table entry, so it is Proxy.
const PROXIED: &str = "proxied_sample";
/// A read-only tool that declares an effect. Its handler records `effect`, not `native`.
const EFFECT: &str = "effect_sample";
/// A read-only tool whose answer is the principal it runs under.
const PRINCIPAL: &str = "principal_sample";

/// The recorded events, whether the native leg hangs, and a signal raised on each push.
#[derive(Default)]
struct Trace(Mutex<Vec<(&'static str, Value)>>, bool, tokio::sync::Notify);

impl Trace {
    fn push(&self, name: &'static str, value: Value) {
        self.0.lock().unwrap().push((name, value));
        self.2.notify_one();
    }

    fn take(&self) -> Vec<(&'static str, Value)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Input {
    sample: String,
}

/// Each native leg's caller, and whether it was handed a dispatch carrier.
type Callers = Arc<Mutex<Vec<(Option<ToolCaller>, bool)>>>;

/// The fixture tools, with `extra` ([`PRINCIPAL`] or [`EFFECT`]) among them when it is set.
struct Family {
    trace: Arc<Trace>,
    extra: Option<&'static str>,
    callers: Callers,
}

impl Family {
    /// The read-only tool that answers with the principal its handler is given.
    fn principal(&self) -> ToolDefinition {
        let trace = Arc::clone(&self.trace);
        let callers = Arc::clone(&self.callers);
        ToolDefinition::new(
            PRINCIPAL,
            "Native description.",
            move |context: ToolContext, _input: Input| {
                let trace = Arc::clone(&trace);
                let callers = Arc::clone(&callers);
                async move {
                    callers
                        .lock()
                        .unwrap()
                        .push((context.caller, context.dispatch_authority.is_some()));
                    trace.push("native", json!({"principal": context.principal}));
                    Ok(json!({"principal": context.principal}))
                }
            },
        )
        .read_only(true)
    }
}

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let tool = |name| {
            let trace = Arc::clone(&self.trace);
            ToolDefinition::new(
                name,
                "Native description.",
                move |context: ToolContext, input: Input| {
                    let trace = Arc::clone(&trace);
                    async move {
                        let event = if name == EFFECT { "effect" } else { "native" };
                        trace.push(event, json!({"session": context.session_id, "project": context.project_id, "sample": input.sample}));
                        if trace.1 {
                            std::future::pending::<()>().await;
                        }
                        Ok(json!({"ok": "native answer"}))
                    }
                },
            )
        };
        ToolServer::new(
            SERVER,
            "Compare fixtures",
            [
                tool(READ).brief("Native description.").read_only(true),
                tool(WRITE).read_only(false),
                tool(DEFAULT),
                tool(PROXIED).read_only(true),
            ]
            .into_iter()
            .chain(self.extra.map(|name| match name {
                PRINCIPAL => self.principal(),
                _ => tool(name).read_only(true).nested_callable(false),
            }))
            .collect(),
        )
    }
}

struct Sessions(Arc<Pool>);

impl CallerSessions for Sessions {
    fn resolve<'a>(
        &'a self,
        parts: &'a Parts,
        reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            if reference != CALLER_REF {
                return None;
            }
            let authority = EffectAuthority::from_verified(parts, &self.0).await.ok()?;
            Some(
                CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into()))
                    .with_authority(authority),
            )
        })
    }
}

struct Completion(Arc<Trace>);

impl PostDispatch for Completion {
    fn after<'a>(
        &'a self,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
        result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.0.push("complete", result.clone()) })
    }
}

struct Worker(Arc<Trace>);

impl WorkerChannel for Worker {
    async fn exchange(&mut self, bytes: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(bytes).map_err(|_| ChannelError)?;
        let request = &frame["body"]["params"]["request"];
        self.0.push("policy", request.clone());
        let result = json!({
            "decision": "allow", "outcome_class": "allowed", "ticket": "fixture-ticket",
            "server_name": request["server_name"], "tool_name": request["tool_name"],
            "arguments": {"sample": "decided"}, "effective_session_id": CALLER_SESSION,
            "project_id": CALLER_PROJECT, "dispatch_project_id": CALLER_PROJECT,
        });
        Ok(serde_json::to_vec(&json!({
            "protocol_version": 1, "operation_id": frame["operation_id"],
            "generation": frame["generation"], "result": result,
        }))
        .unwrap())
    }
}

async fn endpoint_call(
    State(trace): State<Arc<Trace>>,
    bytes: Bytes,
    tool_result: Option<Value>,
) -> Response {
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    trace.push("endpoint", request.clone());
    // Python's request principal reads an API key as the operator.
    let (result_type, result) = match tool_result {
        Some(result) => ("call_tool_result", result),
        None if request["tool_name"] == PRINCIPAL => ("dict", json!({"principal": "operator"})),
        None => ("dict", json!({"ok": "python answer"})),
    };
    // Python resolves these two samples, as it resolves a reference or an alias.
    let (tool, arguments) = match request["arguments"]["sample"].as_str() {
        Some("short") => (request["tool_name"].clone(), json!({"sample": "resolved"})),
        Some("elsewhere") => (json!(PROXIED), request["arguments"].clone()),
        _ => (request["tool_name"].clone(), request["arguments"].clone()),
    };
    json_response(
        200,
        &json!({
            "compat": 1, "dispatched": true, "outcome_class": "executed", "result_type": result_type,
            "server_name": request["server_name"], "tool_name": tool,
            "arguments": arguments, "effective_session_id": CALLER_SESSION,
            "project_id": CALLER_PROJECT, "result": result,
        }),
    )
}

async fn endpoint_schema(bytes: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    json_response(
        200,
        &json!({"success": true, "tool": {"name": request["tool_name"], "description": "Python description."}}),
    )
}

fn listed() -> Value {
    json!({"success": true, "tools": [
        {"name": WRITE, "brief": "Python brief."},
        {"name": "python_only", "brief": "Python only."},
        {"name": READ, "brief": "Native description."}
    ], "tool_count": 3})
}

/// Python's answer to `GET /api/mcp/tools`: every server's list, keyed by server.
fn listed_all() -> Value {
    json!({"success": true, "tools": {SERVER: listed()["tools"]}, "server_count": 1})
}

/// The endpoint's caller context for a REST request: the fixture caller, whose project is
/// also the project the endpoint dispatches in.
async fn endpoint_context(State(trace): State<Arc<Trace>>, bytes: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    trace.push("context", request);
    json_response(
        200,
        &json!({
            "compat": 1, "session_id": CALLER_SESSION, "project_id": CALLER_PROJECT,
            "dispatch_project_id": CALLER_PROJECT,
        }),
    )
}

/// Python's own `POST /api/mcp/tools/schema` answer: the registered definition of the read
/// tool as Python's internal registry describes it, and its own description of any other.
fn python_schema(request: &Value, read_schema: &Value) -> Value {
    let description = if request["tool_name"] == READ {
        "Native description."
    } else {
        "Python description."
    };
    json!({
        "success": true, "name": request["tool_name"], "inputSchema": read_schema,
        "server": request["server_name"], "description": description,
    })
}

/// Python's answer to a schema lookup with an integer serde_json cannot hold, so the
/// gateway serves it unread.
const UNREAD_SCHEMA: &str = r#"{"success": true, "size": 123456789012345678901234567890}"#;

/// Rust's lease writes, noted in the order they are made.
struct LeaseTrace(Arc<Trace>);

impl LeaseStore for LeaseTrace {
    fn append<'a>(
        &'a self,
        session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.0
                .push("rust", json!({"session": session_id, "entry": entry}));
            Ok(())
        })
    }
}

/// Makes the compare log of `home` a FIFO and opens its read end, so a record's arrival is
/// an event and a full pipe holds the next write.
pub(crate) fn piped_log(home: &Path) -> AsyncFd<File> {
    let path = log_path(home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `name` is a valid NUL-terminated string that outlives the call.
    let status = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(status, 0, "create the fifo");
    let reader = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .unwrap();
    AsyncFd::new(reader).unwrap()
}

/// A full compare log. Dropping it, on a panic too, drains the pipe and so releases the
/// write it holds; the emptied pipe has room for every record of one request.
struct LogHold<'a>(&'a Fixture);

impl Drop for LogHold<'_> {
    fn drop(&mut self) {
        self.0.records();
    }
}

/// One discovery request.
enum Ask {
    Rest(Method, &'static str, Option<Value>),
    Mcp(&'static str, Value),
}

struct NoUpstream;

impl Upstream for NoUpstream {
    fn send<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        panic!("the REST entry must use the bound compatibility endpoint")
    }
}

struct SessionProbe;

impl InternalCall for SessionProbe {
    fn forward<'a>(
        &'a self,
        _: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response, InternalCallError>> {
        Box::pin(async move {
            let bytes = axum::body::to_bytes(outbound.body, 64 * 1024)
                .await
                .unwrap();
            let message: Value = serde_json::from_slice(&bytes).unwrap();
            Ok(json_response(
                200,
                &json!({"jsonrpc": "2.0", "id": message["id"], "result": {}}),
            ))
        })
    }
}

struct Fixture {
    door: FrontDoor,
    home: tempfile::TempDir,
    trace: Arc<Trace>,
    callers: Callers,
    /// Inside the endpoint's call, before it runs.
    endpoint: Arc<Park>,
    /// Every schema request the stand-in served, Python's route and the endpoint's, in order.
    schemas: Arc<Trace>,
    /// Every schema lease written, by Rust's store and where Python's route writes its own.
    leases: Arc<Trace>,
    /// Python's answer to the per-server list route.
    python_list: Arc<Mutex<(u16, Value)>>,
    /// The read end of the compare log's FIFO.
    log_reader: AsyncFd<File>,
    /// The bytes read after the log's last whole line, and every record read so far.
    read: Mutex<(Vec<u8>, Vec<Record>)>,
    tools: Arc<NativeTools>,
    state: FrontDoorState,
    _worker: ExchangeDriver,
    _endpoint: tokio::task::JoinHandle<()>,
    _status: watch::Sender<BackendStatus>,
    _credentials: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::built(false, None, None).await
    }

    async fn with_hanging_native(hangs: bool) -> Self {
        Self::built(hangs, None, None).await
    }

    /// The fixture with [`PRINCIPAL`] or [`EFFECT`] registered and compared too.
    async fn with_tool(name: &'static str) -> Self {
        Self::built(false, Some(name), None).await
    }

    async fn built(hangs: bool, extra: Option<&'static str>, tool_result: Option<Value>) -> Self {
        let trace = Arc::new(Trace(Mutex::default(), hangs, tokio::sync::Notify::new()));
        let callers = Arc::new(Mutex::new(Vec::new()));
        let registry = ToolRegistry::new(vec![Box::new(Family {
            trace: Arc::clone(&trace),
            extra,
            callers: Arc::clone(&callers),
        })])
        .unwrap();
        let read_schema = registry.tool(SERVER, READ).unwrap().input_schema().clone();
        let schemas = Arc::new(Trace::default());
        let (python_schemas, endpoint_schemas) = (Arc::clone(&schemas), Arc::clone(&schemas));
        let leases = Arc::new(Trace::default());
        let python_leases = Arc::clone(&leases);
        let python_list = Arc::new(Mutex::new((200, listed())));
        let server_list = Arc::clone(&python_list);
        let endpoint_park: Arc<Park> = Arc::default();
        let park = Arc::clone(&endpoint_park);
        // One stand-in serves the endpoint and Python's own routes; the door relays to it.
        let router = Router::new()
            .route(
                COMPAT_CALL_PATH,
                post(move |state, bytes| {
                    let (park, tool_result) = (Arc::clone(&park), tool_result.clone());
                    async move {
                        park.pass().await;
                        endpoint_call(state, bytes, tool_result).await
                    }
                }),
            )
            .route(
                "/api/internal/mcp-compat/tools/context",
                post(endpoint_context),
            )
            .route(
                "/api/internal/mcp-compat/tools/schema",
                post(move |bytes: Bytes| async move {
                    endpoint_schemas.push("endpoint", serde_json::from_slice(&bytes).unwrap());
                    endpoint_schema(bytes).await
                }),
            )
            .route(
                "/api/internal/mcp-compat/tools/list",
                post(|| async { json_response(200, &listed()) }),
            )
            .route(
                // Python resolves an alias, so the alias lists its target.
                "/api/mcp/{server}/tools",
                get(
                    move |axum::extract::Path(server): axum::extract::Path<String>| async move {
                        if server != SERVER && server != ALIAS {
                            return json_response(200, &json!({}));
                        }
                        let (status, answer) = server_list.lock().unwrap().clone();
                        json_response(status, &answer)
                    },
                ),
            )
            .route(
                "/api/mcp/tools",
                get(|| async { json_response(200, &listed_all()) }),
            )
            .route(
                "/api/mcp/tools/schema",
                post(move |headers: HeaderMap, bytes: Bytes| async move {
                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                    python_schemas.push("python", request.clone());
                    // Python looks a wrapped or padded name up as the tool it names.
                    let tool = py_strip(request["tool_name"].as_str().unwrap());
                    let tool = tool.rsplit("__").next().unwrap();
                    let named = json!({"server_name": SERVER, "tool_name": tool});
                    // Python's route writes a lease for a session-bound caller alone.
                    let header = |name: &str| headers.get(name).and_then(|it| it.to_str().ok());
                    if header("authorization").is_some_and(|it| it == agent_bearer(&SIGNING_KEY)) {
                        let entry = format!("{SERVER}:{tool}");
                        let session = header("x-gobby-session-id");
                        python_leases.push("python", json!({"session": session, "entry": entry}));
                    }
                    if tool == DEFAULT {
                        return Response::builder()
                            .header("content-type", "application/json")
                            .body(Body::from(UNREAD_SCHEMA))
                            .unwrap();
                    }
                    json_response(200, &python_schema(&named, &read_schema))
                }),
            )
            .fallback(|| async { json_response(200, &json!({})) })
            .with_state(Arc::clone(&trace));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let secret =
            Arc::new(AuthState::new("fixture-secret".into(), None, Default::default()).unwrap());
        let client = CompatClient::new(
            InternalCaller::new(FrontDoorState::new(address, BackendState::Down, secret)),
            16 * 1024 * 1024,
            2,
        )
        .with_deadlines(Duration::ZERO, CONNECT_TIMEOUT);
        let (retire, _retired) = mpsc::unbounded_channel();
        let (worker, exchange) = ExchangeDriver::spawn(
            Worker(Arc::clone(&trace)),
            WorkerSession::new(1).unwrap(),
            retire,
        );
        let (_publish, current) = watch::channel(Some(exchange));
        let proxy = serve_proxy(WorkerHandle::new(current), client);
        let home = tempfile::tempdir().unwrap();
        let credentials = credential_home();
        let log_reader = piped_log(home.path());
        let log = Arc::new(CompareLog::open(home.path()).unwrap());
        let compared = [READ, WRITE, DEFAULT].into_iter().chain(extra);
        let table = BackendTable::new(
            compared.map(|tool| (ToolKey::new(SERVER, tool), Backend::Compare)),
            None,
        )
        .unwrap()
        .with_aliases(AliasTable::new([(ALIAS.into(), SERVER.into())]).unwrap());
        // API-key resolution only checks the verified request. It never checks out this pool.
        // As the serve pool, a REST call's reads of it fall back to their defaults.
        let url = gobby_test_support::hub_guard::database_url_for_tests().unwrap();
        let pool = Pool::build(
            &url,
            PoolSettings {
                application_name: "gobby-gdaemon-compare-test".into(),
                max_size: 2,
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        let pool = Arc::new(pool);
        let tools = NativeTools::new(registry, table, Arc::new(Sessions(Arc::clone(&pool))))
            .with_proxy(proxy)
            .with_compare(CompareBackend::new(Arc::clone(&log)))
            .with_leases(Arc::new(Leases::new(Arc::new(LeaseTrace(Arc::clone(
                &leases,
            ))))))
            .with_post_dispatch(Arc::new(Completion(Arc::clone(&trace))));
        let mut extensions = Extensions::new();
        extensions.insert(tools);
        extensions.insert(Arc::new(SessionProbe) as Arc<dyn InternalCall>);
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        handles.serve_pool = Some(pool);
        let context = handles
            .install(extensions, GatewayMount::Native, no_node_name())
            .await;
        let runtime = context.extension::<NativeRuntime>().unwrap();
        let tools = Arc::clone(runtime.tools().unwrap());
        let sessions = runtime.sessions().unwrap();
        sessions.admit(SESSION, api_key_owner(KEY), &sessions.snapshot());
        let auth = auth(Arc::new(FixedKey(KEY)));
        let state = FrontDoorState {
            context: Arc::new(context),
            compare_log: Some(log),
            ..FrontDoorState::new(address, BackendState::Down, auth)
        }
        .with_credential_home(credentials.path().to_owned())
        .with_agent_authority(Arc::new(EveryAgentLive));
        let routes = RouteTable::new(
            &GatewayMount::Native.families(FAMILIES),
            &BTreeMap::from([("health".into(), RouteBackend::Compare)]),
            &state,
        );
        Self {
            door: FrontDoor::new(state.clone(), routes),
            home,
            trace,
            callers,
            endpoint: endpoint_park,
            schemas,
            leases,
            python_list,
            log_reader,
            read: Mutex::default(),
            tools,
            state,
            _worker: worker,
            _endpoint: endpoint,
            _status: status,
            _credentials: credentials,
        }
    }

    async fn mcp(&self, method: &str, mut arguments: Value) -> Value {
        arguments["session_id"] = json!(CALLER_REF);
        if arguments.get("server_name").is_none() {
            arguments["server_name"] = json!(SERVER);
        }
        let response = send(
            &self.door,
            &Probe::post(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": method, "arguments": arguments},
            })),
        )
        .await;
        assert_eq!(response.status, 200, "{}", response.body);
        let event = response
            .body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect(
                "the gateway answers with an event; the stand-in Python a call proxies to has none",
            );
        serde_json::from_str::<Value>(event).unwrap()["result"].clone()
    }

    /// A REST request `method path` with JSON `body`, as an API key: its status and body.
    async fn rest(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let key = [("authorization", bearer_key())];
        Self::rest_as(&self.door, &key, method, path, body).await
    }

    /// The same request from the agent bearer bound to [`AGENT_SESSION`], with the identity
    /// headers the REST routes bind.
    async fn rest_as_agent(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let agent = [
            ("authorization", agent_bearer(&SIGNING_KEY)),
            ("x-gobby-session-id", AGENT_SESSION.to_owned()),
            ("x-gobby-caller-project-id", CALLER_PROJECT.to_owned()),
        ];
        Self::rest_as(&self.door, &agent, method, path, body).await
    }

    /// A REST request `method path` with JSON `body` and `headers`: its status and body.
    async fn rest_as(
        door: &FrontDoor,
        headers: &[(&str, String)],
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:60887");
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let body = match body {
            Some(body) => {
                let text = body.to_string();
                request = request
                    .header("content-type", "application/json")
                    .header("content-length", text.len());
                Body::from(text)
            }
            None => Body::empty(),
        };
        let response = door
            .handle(
                request.body(body).unwrap(),
                "127.0.0.1:31337".parse().unwrap(),
                false,
            )
            .await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// Sends `ask` and returns its answer's body.
    async fn ask(&self, ask: Ask) -> Value {
        match ask {
            Ask::Rest(method, path, body) => self.rest(method, path, body).await.1,
            Ask::Mcp(method, arguments) => self.mcp(method, arguments).await,
        }
    }

    /// Fills the compare log's pipe with blank lines, so the next record's write blocks
    /// until the returned hold is dropped.
    fn hold_log(&self) -> LogHold<'_> {
        let mut writer = File::options()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(log_path(self.home.path()))
            .unwrap();
        let hold = LogHold(self);
        while writer.write(&[b'\n'; 512]).is_ok() {}
        let full = loop {
            if let Err(error) = writer.write(b"\n") {
                break error;
            }
        };
        assert_eq!(full.kind(), ErrorKind::WouldBlock, "the pipe is full");
        hold
    }

    /// Every record written so far.
    fn records(&self) -> Vec<Record> {
        let mut read = self.read.lock().unwrap();
        let (pending, records) = &mut *read;
        let mut chunk = [0; 4096];
        loop {
            match self.log_reader.get_ref().read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => pending.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("read the compare log: {error}"),
            }
        }
        let whole = pending
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        let lines: Vec<u8> = pending.drain(..whole).collect();
        records.extend(
            lines
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_slice::<Record>(line).unwrap()),
        );
        records.clone()
    }

    async fn wait_for_record(&self) -> Record {
        self.wait_for_records(1).await.remove(0)
    }

    /// The first `count` records, once that many are written.
    async fn wait_for_records(&self, count: usize) -> Vec<Record> {
        tokio::time::timeout(CONNECT_TIMEOUT * 2, async {
            loop {
                let mut records = self.records();
                if records.len() >= count {
                    records.truncate(count);
                    break records;
                }
                // Cleared before the next read, so a write after that read wakes this again.
                self.log_reader.readable().await.unwrap().clear_ready();
            }
        })
        .await
        .expect("every comparison is recorded by the call deadline")
    }
}

#[tokio::test]
async fn read_compares_the_decided_call_and_completes_the_python_answer_once() {
    let fixture = Fixture::new().await;
    let answer = fixture
        .mcp(
            "call_tool",
            json!({"tool_name": READ, "arguments": {"sample": "original"}}),
        )
        .await;
    assert!(answer.to_string().contains("python answer"), "{answer}");
    let record = fixture.wait_for_record().await;
    let mut events = fixture.trace.take();
    events[2..].sort_by_key(|(name, _)| *name == "complete");
    assert_eq!(
        events.iter().map(|(event, _)| *event).collect::<Vec<_>>(),
        ["policy", "endpoint", "native", "complete"],
        "Compare read must run both legs after one policy pass"
    );
    assert_eq!(events[1].1["prepared"]["ticket"], "fixture-ticket");
    assert_eq!(events[1].1["arguments"], json!({"sample": "decided"}));
    assert_eq!(
        events[2].1,
        json!({"session": CALLER_SESSION, "project": CALLER_PROJECT, "sample": "decided"})
    );
    assert_eq!(events[3].1, json!({"ok": "python answer"}));
    assert_eq!(fixture.records().len(), 1);
    assert_eq!(
        record.ledger_key.as_deref(),
        Some("MCP HTTP gobby:call_tool")
    );
    assert_eq!(record.outcome, Outcome::Diff);
}

/// A Compare read whose `/mcp` connection drops while the endpoint runs it still finishes:
/// Python's answer is completed once and compared with the native read.
#[tokio::test]
async fn a_compare_read_outlives_its_dropped_connection() {
    let fixture = Fixture::new().await;
    fixture.endpoint.arm();
    let arguments = json!({"tool_name": READ, "arguments": {"sample": "original"}});
    tokio::select! {
        answer = fixture.mcp("call_tool", arguments) => {
            panic!("the call answered before its connection dropped: {answer}")
        }
        () = fixture.endpoint.reached() => {}
    }
    fixture.endpoint.open();
    let mut events = Vec::new();
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        while !["native", "complete"]
            .iter()
            .all(|step| events.iter().any(|(event, _)| event == step))
        {
            fixture.trace.2.notified().await;
            events.extend(fixture.trace.take());
        }
    })
    .await;
    let mut steps: Vec<_> = events.iter().map(|(event, _)| *event).collect();
    steps.sort_unstable();
    assert_eq!(
        (finished.is_ok(), steps),
        (true, vec!["complete", "endpoint", "native", "policy"])
    );
    assert_eq!(fixture.wait_for_record().await.outcome, Outcome::Diff);
}

#[tokio::test]
async fn compare_mcp_shapes_the_legacy_tool_result_after_completion() {
    let tool_result = json!({
        "content": [{"type": "text", "text": "fixture", "annotations": null, "_meta": null}],
        "isError": false,
        "resultType": "complete",
    });
    let fixture = Fixture::built(false, None, Some(tool_result.clone())).await;
    let answer = fixture
        .mcp(
            "call_tool",
            json!({"tool_name": READ, "arguments": {"sample": "original"}}),
        )
        .await;
    assert_eq!(
        answer,
        json!({"content": [{"type": "text", "text": "fixture"}], "isError": false}),
    );
    let events = fixture.trace.take();
    let completed = events
        .iter()
        .find(|(name, _)| *name == "complete")
        .map(|(_, result)| result);
    assert_eq!(completed, Some(&tool_result));
    assert_eq!(fixture.wait_for_record().await.outcome, Outcome::Diff);
}

#[tokio::test]
async fn mcp_answers_while_the_native_read_is_hanging() {
    let fixture = Fixture::with_hanging_native(true).await;
    let answer = tokio::time::timeout(
        CONNECT_TIMEOUT / 2,
        fixture.mcp(
            "call_tool",
            json!({"tool_name": READ, "arguments": {"sample": "original"}}),
        ),
    )
    .await
    .expect("MCP must serve the Python answer while the native read hangs");
    assert!(answer.to_string().contains("python answer"), "{answer}");
    assert_eq!(
        fixture.wait_for_record().await.outcome,
        Outcome::NativeError
    );
}

#[tokio::test]
async fn writes_and_unmarked_tools_run_python_once() {
    let fixture = Fixture::new().await;
    for tool in [WRITE, DEFAULT] {
        let result = fixture
            .mcp(
                "call_tool",
                json!({"tool_name": tool, "arguments": {"sample": "original"}}),
            )
            .await;
        assert!(result.to_string().contains("python answer"), "{result}");
        assert_eq!(
            fixture
                .trace
                .take()
                .into_iter()
                .map(|(event, _)| event)
                .collect::<Vec<_>>(),
            ["policy", "endpoint", "complete"]
        );
    }
    assert!(fixture.records().is_empty());
}

/// A shadow run would repeat a declared effect Python already had, so only the ordinary read
/// runs natively. That read is called second: its record means an earlier shadow has started.
#[tokio::test]
async fn a_read_only_tool_that_declares_an_effect_is_never_shadow_run() {
    let fixture = Fixture::with_tool(EFFECT).await;
    for tool in [EFFECT, READ] {
        let answer = fixture
            .mcp(
                "call_tool",
                json!({"tool_name": tool, "arguments": {"sample": "original"}}),
            )
            .await;
        assert!(answer.to_string().contains("python answer"), "{answer}");
    }
    fixture.wait_for_record().await;

    let events = fixture.trace.take();
    let runs = |event| events.iter().filter(|(name, _)| *name == event).count();
    assert_eq!(
        [runs("endpoint"), runs("effect"), runs("native")],
        [2, 0, 1],
        "Python runs both calls, and only the ordinary read runs natively: {events:?}"
    );
}

#[tokio::test]
async fn unreachable_python_rest_tools_answer_the_whole_proxy_mount_response() {
    let mut fixture = Fixture::new().await;
    fixture._endpoint.abort();
    assert!((&mut fixture._endpoint).await.unwrap_err().is_cancelled());

    let state = fixture.state.clone();
    let routes = RouteTable::new(
        &GatewayMount::Proxy.families(FAMILIES),
        &BTreeMap::new(),
        &state,
    );
    let whole_proxy = FrontDoor::new(state, routes);
    let headers = [("authorization", bearer_key())];
    let path = "/api/mcp/tools/call";
    for (tool, backend) in [(READ, "Compare"), (PROXIED, "Proxy")] {
        let body =
            json!({"server_name": SERVER, "tool_name": tool, "arguments": {"sample": "original"}});
        let expected = Fixture::rest_as(
            &whole_proxy,
            &headers,
            Method::POST,
            path,
            Some(body.clone()),
        )
        .await;
        assert_eq!(expected.0, 503);
        assert_eq!(expected.1["status"], "unavailable");
        assert_eq!(expected.1["backend"]["state"], "down");

        let observed = fixture.rest(Method::POST, path, Some(body)).await;
        assert!(fixture.trace.take().is_empty(), "{backend} dispatched work");
        assert_eq!(observed, expected, "{backend} REST outage response");
    }
}

#[tokio::test]
async fn schema_and_list_serve_python_and_compare_by_tool_name() {
    let fixture = Fixture::new().await;
    let schema = fixture
        .mcp("get_tool_schema", json!({"tool_name": READ}))
        .await;
    assert_eq!(
        schema["structuredContent"]["tool"]["description"],
        "Python description."
    );
    fixture.wait_for_records(1).await;
    let list = fixture.mcp("list_tools", json!({})).await;
    assert_eq!(list["structuredContent"], listed());
    assert!(fixture.trace.take().is_empty());
    fixture.wait_for_records(4).await;
    let records = fixture.records();
    assert_eq!(records.len(), 4);
    assert_eq!(
        records[0].ledger_key.as_deref(),
        Some("MCP HTTP gobby:get_tool_schema")
    );
    assert_eq!(records[0].outcome, Outcome::Diff);
    assert!(
        records[1..]
            .iter()
            .all(|row| row.ledger_key.as_deref() == Some("MCP HTTP gobby:list_tools"))
    );
    assert_eq!(
        records[1..]
            .iter()
            .filter(|row| row.outcome == Outcome::Match)
            .count(),
        1
    );
    assert_eq!(
        records[1..]
            .iter()
            .filter(|row| row.detail.as_deref() == Some("endpoint entry missing"))
            .count(),
        1
    );
}

/// A list naming an alias compares as the same list naming its target.
#[tokio::test]
async fn an_aliased_list_compares_as_its_target() {
    let mut compared = Vec::new();
    for server in [SERVER, ALIAS] {
        let fixture = Fixture::new().await;
        let list = fixture
            .mcp("list_tools", json!({"server_name": server}))
            .await;
        assert_eq!(list["structuredContent"], listed(), "{server}");
        let mut rows: Vec<_> = fixture
            .wait_for_records(3)
            .await
            .into_iter()
            .map(|row| (row.ledger_key, row.outcome, row.detail))
            .collect();
        rows.sort_by_key(|row| format!("{row:?}"));
        compared.push(rows);
    }
    assert_eq!(compared[0].len(), 3);
    assert_eq!(compared[1], compared[0]);
}

#[tokio::test]
async fn whole_family_comparison_has_no_per_tool_ledger_key() {
    let fixture = Fixture::new().await;
    let request = axum::http::Request::get("/api/health")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = fixture
        .door
        .handle(request, "127.0.0.1:31337".parse().unwrap(), false)
        .await;
    assert_eq!(response.status(), 200);
    fixture.wait_for_records(1).await;
    let records = fixture.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].family, "health");
    assert_eq!(records[0].ledger_key, None);
}

#[tokio::test]
async fn rest_reads_take_one_admit_and_skip_the_policy_for_an_unmarked_key() {
    assert_eq!(rest_read(false).await, Outcome::Diff);
}

#[tokio::test]
async fn rest_answers_while_the_native_read_is_hanging() {
    assert_eq!(rest_read(true).await, Outcome::NativeError);
}

/// An unmarked read is compared as Python ran it. One that Python resolved to a tool with no
/// Compare entry answers Python's result and runs no native read.
#[tokio::test]
async fn an_unmarked_read_is_compared_as_the_endpoint_ran_it() {
    let fixture = Fixture::new().await;
    for sample in ["elsewhere", "short"] {
        let call = json!({
            "server_name": SERVER, "tool_name": READ, "arguments": {"sample": sample},
        });
        let (status, answer) = fixture
            .rest(Method::POST, "/api/mcp/tools/call", Some(call))
            .await;
        assert_eq!(status, 200, "{sample}: {answer}");
        assert!(
            answer.to_string().contains("python answer"),
            "{sample}: {answer}"
        );
    }
    fixture.wait_for_record().await;
    let native: Vec<Value> = fixture
        .trace
        .take()
        .into_iter()
        .filter(|(name, _)| *name == "native")
        .map(|(_, read)| read["sample"].clone())
        .collect();
    assert_eq!(native, [json!("resolved")]);
    assert_eq!(fixture.records().len(), 1);
}

/// One unmarked REST read of the Compare tool through the call entry, then the same call id
/// again. Returns the read's recorded outcome.
async fn rest_read(hangs: bool) -> Outcome {
    let fixture = Fixture::with_hanging_native(hangs).await;
    let mut request = axum::http::Request::post("/api/mcp/tools/call")
        .header("authorization", bearer_key())
        .body(axum::body::Body::empty())
        .unwrap();
    assert!(fixture.state.auth.authenticate(&mut request).await.is_ok());
    assert!(
        gobby_daemon::front_door::admission::attach(&fixture.state, &mut request)
            .await
            .is_none()
    );
    let (inbound, _) = request.into_parts();
    let registry = Arc::new(Registry::new());
    let entry = CallEntry::new(
        Arc::clone(&fixture.tools),
        Arc::clone(&registry),
        Arc::new(NoUpstream),
    );
    let scope = Scope::new(CALLER_SESSION.to_owned());
    let arguments = json!({"sample": "original"});
    let body = json!({"server_name": SERVER, "tool_name": READ, "arguments": arguments});
    let request = |context, pass_runs| RestEntryCall {
        inbound: &inbound,
        scope: Some(&scope),
        call_id: Some("fixture-id"),
        context,
        served: Served::RestCall,
        pass_runs,
        offload: true,
        cli_internal: false,
        timeout: None,
        intent: None,
        body: &body,
        call: CanonicalCall {
            server: SERVER.into(),
            tool: READ.into(),
            arguments: arguments.as_object().unwrap().clone(),
        },
        caller_server: SERVER.into(),
    };
    // The route passes false for an unmarked API-key request.
    let context = fixture
        .tools
        .sessions()
        .resolve(&inbound, CALLER_REF, None)
        .await
        .unwrap();
    let answer = tokio::time::timeout(
        CONNECT_TIMEOUT / 2,
        entry.call_rest(request(context, false)),
    )
    .await
    .expect("REST must serve the Python answer while the native read hangs");
    assert_eq!(answer.result, json!({"ok": "python answer"}));
    let record = fixture.wait_for_record().await;
    let mut events = fixture.trace.take();
    events[1..].sort_by_key(|(name, _)| *name == "complete");
    assert_eq!(
        events.iter().map(|(event, _)| *event).collect::<Vec<_>>(),
        ["endpoint", "native", "complete"]
    );
    assert!(events[0].1.get("prepared").is_none());
    assert_eq!(events[1].1["sample"], "original");
    assert_eq!(
        record.ledger_key.as_deref(),
        Some("HTTP POST /api/mcp/tools/call")
    );

    let context = fixture
        .tools
        .sessions()
        .resolve(&inbound, CALLER_REF, None)
        .await
        .unwrap();
    let duplicate = entry.call_rest(request(context, false)).await;
    assert_eq!(duplicate.result["error_code"], "DUPLICATE_CALL_ID");
    assert!(fixture.trace.take().is_empty());
    assert_eq!(registry.held(&scope), 1);
    record.outcome
}

/// Each record's outcome and detail, sorted.
fn outcomes(records: &[Record]) -> Vec<(Outcome, Option<&str>)> {
    let mut outcomes: Vec<_> = records
        .iter()
        .map(|row| (row.outcome, row.detail.as_deref()))
        .collect();
    outcomes.sort();
    outcomes
}

/// Both REST list routes answer Python's own list as it stands, and compare each Compare
/// entry the listing concerns by name against it, under the route's own ledger key.
#[tokio::test]
async fn rest_list_routes_serve_python_and_compare_by_tool_name() {
    let fixture = Fixture::new().await;
    let one = fixture
        .rest(Method::GET, "/api/mcp/fixture-compare/tools", None)
        .await;
    fixture.wait_for_records(3).await;
    let all = fixture.rest(Method::GET, "/api/mcp/tools", None).await;
    assert_eq!((one, all), ((200, listed()), (200, listed_all())));
    assert!(fixture.trace.take().is_empty());
    fixture.wait_for_records(6).await;
    let records = fixture.records();
    let keys: Vec<Option<&str>> = records
        .iter()
        .map(|row| row.ledger_key.as_deref())
        .collect();
    assert_eq!(
        keys,
        [
            [Some("HTTP GET /api/mcp/{server_name}/tools"); 3],
            [Some("HTTP GET /api/mcp/tools"); 3]
        ]
        .concat(),
        "each Compare entry of each listing writes one record"
    );
    let mut expected = vec![
        (Outcome::Match, None),
        (Outcome::Diff, Some("endpoint entry missing")),
        (Outcome::Diff, Some("result differs")),
    ];
    expected.sort();
    assert_eq!(outcomes(&records[..3]), expected);
    assert_eq!(outcomes(&records[3..]), expected);
}

/// Every discovery answer that is compared reaches its caller while the comparison's ledger
/// write is held: the REST list routes, the REST schema route, its answer only Python reads,
/// and both `/mcp` discovery tools.
///
/// The requests run on a runtime of their own. A handler that blocks in the write stops the
/// timers and I/O of the runtime it runs on, and the test's must go on to time it out.
#[test]
fn discovery_answers_while_the_ledger_write_is_held() {
    let runtime = |builder: &mut tokio::runtime::Builder| builder.enable_all().build().unwrap();
    let requests = runtime(tokio::runtime::Builder::new_multi_thread().worker_threads(1));
    let test = runtime(&mut tokio::runtime::Builder::new_current_thread());
    let blocked = test.block_on(answers_waiting_for_the_ledger(requests.handle()));
    assert_eq!(
        blocked,
        Vec::<&str>::new(),
        "these answers waited for the ledger write"
    );
}

/// The discovery surfaces whose answer, asked on `requests`, waits for a held ledger write.
/// Every held write is released and every request joined before this returns.
async fn answers_waiting_for_the_ledger(requests: &tokio::runtime::Handle) -> Vec<&'static str> {
    let fixture = Arc::new(Fixture::new().await);
    let schema = |tool: &str| {
        let body = json!({"server_name": SERVER, "tool_name": tool});
        Ask::Rest(Method::POST, "/api/mcp/tools/schema", Some(body))
    };
    let one = Ask::Rest(Method::GET, "/api/mcp/fixture-compare/tools", None);
    let every = Ask::Rest(Method::GET, "/api/mcp/tools", None);
    let mcp_schema = Ask::Mcp("get_tool_schema", json!({"tool_name": READ}));
    let mut blocked = Vec::new();
    let mut written = 0;
    for (surface, records, ask) in [
        ("one server's list", 3, one),
        ("every server's list", 3, every),
        ("schema", 1, schema(READ)),
        ("unread schema", 1, schema(DEFAULT)),
        ("mcp schema", 1, mcp_schema),
        ("mcp list", 3, Ask::Mcp("list_tools", json!({}))),
    ] {
        let hold = fixture.hold_log();
        let asking = Arc::clone(&fixture);
        let mut answer = requests.spawn(async move { asking.ask(ask).await });
        let held = tokio::time::timeout(CONNECT_TIMEOUT / 2, &mut answer).await;
        drop(hold);
        written += records;
        fixture.wait_for_records(written).await;
        let answer = match held {
            Ok(answer) => answer,
            Err(_) => {
                blocked.push(surface);
                answer.await
            }
        };
        assert!(answer.unwrap().is_object(), "{surface}");
    }
    blocked
}

/// A per-server list Python answers with either of its not-found shapes stands, and every
/// Compare entry of the server is recorded as missing. No other failure is read so.
#[tokio::test]
async fn a_server_python_does_not_know_records_every_entry_missing() {
    let fixture = Fixture::new().await;
    let path = "/api/mcp/fixture-compare/tools";
    let unknown = |server: &str| {
        let error = format!("Unknown MCP server: '{server}'");
        json!({"detail": {"success": false, "error": error}})
    };
    let internal = format!("Internal server '{SERVER}' not found");
    let failed = json!({"success": false, "error": "Failed to list tools: gone"});
    let mut written = 0;
    for answer in [
        (404, unknown(SERVER)),
        (200, json!({"success": false, "error": internal})),
    ] {
        *fixture.python_list.lock().unwrap() = answer.clone();
        assert_eq!(fixture.rest(Method::GET, path, None).await, answer);
        let records = fixture.wait_for_records(written + 3).await;
        assert_eq!(
            outcomes(&records[written..]),
            [(Outcome::Diff, Some("endpoint entry missing")); 3]
        );
        let key = Some("HTTP GET /api/mcp/{server_name}/tools");
        assert!(records.iter().all(|row| row.ledger_key.as_deref() == key));
        written += 3;
    }
    for answer in [
        (404, unknown("another")),
        (404, json!({"detail": "Not Found"})),
        (200, failed),
        (500, unknown(SERVER)),
    ] {
        *fixture.python_list.lock().unwrap() = answer.clone();
        assert_eq!(fixture.rest(Method::GET, path, None).await, answer);
    }
    *fixture.python_list.lock().unwrap() = (200, listed());
    fixture.rest(Method::GET, path, None).await;
    fixture.wait_for_records(written + 3).await;
    let records = fixture.records();
    assert_eq!(records.len(), written + 3, "only the last list is compared");
    let matched = |row: &Record| row.outcome == Outcome::Match;
    assert!(records[written..].iter().any(matched));
}

/// `include_metrics` read as false, as FastAPI reads it and by its last value, leaves the
/// ordinary list, which is compared. One read as true, or refused, is Python's alone.
#[tokio::test]
async fn a_list_that_declines_metrics_is_compared() {
    let fixture = Fixture::new().await;
    let mut written = 0;
    for flag in [
        "false",
        "0",
        "OFF",
        "n",
        "No",
        "f",
        "true&include_metrics=false",
    ] {
        let path = format!("/api/mcp/tools?include_metrics={flag}");
        let answer = fixture.rest(Method::GET, &path, None).await;
        assert_eq!(answer, (200, listed_all()));
        written += 3;
        fixture.wait_for_records(written).await;
    }
    for flag in ["true", "1", "", "2", "false&include_metrics=true"] {
        let path = format!("/api/mcp/tools?include_metrics={flag}");
        fixture.rest(Method::GET, &path, None).await;
    }
    fixture.rest(Method::GET, "/api/mcp/tools", None).await;
    fixture.wait_for_records(written + 3).await;
    assert_eq!(fixture.records().len(), written + 3);
}

/// A schema lookup is compared under every name Python resolves to the Compare tool: a
/// wrapped tool name, with the server of its own it keeps or the wrapped one it takes, and
/// padded names. A name Python resolves elsewhere or refuses is not.
#[tokio::test]
async fn a_schema_lookup_is_compared_by_the_tool_python_resolves() {
    let fixture = Fixture::new().await;
    let path = "/api/mcp/tools/schema";
    let wrapped = "mcp__fixture-compare__read_sample";
    let mut written = 0;
    for (server, tool) in [
        (SERVER, wrapped),
        ("gobby", wrapped),
        ("?", wrapped),
        (SERVER, "mcp__another__read_sample"),
        (" fixture-compare ", " read_sample\u{1f}"),
    ] {
        let request = json!({"server_name": server, "tool_name": tool});
        let (status, answer) = fixture.rest(Method::POST, path, Some(request)).await;
        assert_eq!((status, &answer["name"]), (200, &json!(READ)));
        let records = fixture.wait_for_records(written + 1).await;
        let outcome = records[written].outcome;
        assert_eq!(outcome, Outcome::Match, "{server}:{tool}");
        written += 1;
    }
    for (server, tool) in [
        ("another", wrapped),
        ("", wrapped),
        (SERVER, "mcp__read_sample"),
    ] {
        let request = json!({"server_name": server, "tool_name": tool});
        fixture.rest(Method::POST, path, Some(request)).await;
    }
    let request = json!({"server_name": SERVER, "tool_name": READ});
    fixture.rest(Method::POST, path, Some(request)).await;
    fixture.wait_for_records(written + 1).await;
    assert_eq!(fixture.records().len(), written + 1);
}

/// The REST schema route answers Python's own schema as it stands and compares it with the
/// registered definition in the route's shape, under the route's own ledger key. A
/// session-bound caller's lookup reaches Python's route once, where its one lease is written,
/// and Rust writes none beside it. The stand-in notes the lease where Python's route writes
/// one; that Python writes it is for Python's own tests.
#[tokio::test]
async fn rest_schema_serves_python_and_compares_the_registered_definition() {
    let fixture = Fixture::new().await;
    let read_schema = fixture
        .tools
        .registry()
        .tool(SERVER, READ)
        .unwrap()
        .input_schema()
        .clone();
    for (index, tool) in [READ, WRITE].into_iter().enumerate() {
        let request = json!({"server_name": SERVER, "tool_name": tool});
        let answer = fixture
            .rest_as_agent(Method::POST, "/api/mcp/tools/schema", Some(request.clone()))
            .await;
        assert_eq!(answer, (200, python_schema(&request, &read_schema)));
        fixture.wait_for_records(index + 1).await;
        // The comparison reads Python's answer and sends no endpoint request of its own.
        assert_eq!(
            fixture.schemas.take(),
            [("python", request)],
            "one Python schema request per call"
        );
        let entry = format!("{SERVER}:{tool}");
        assert_eq!(
            fixture.leases.take(),
            [("python", json!({"session": AGENT_SESSION, "entry": entry}))],
            "one schema lease per call, written by Python's route"
        );
    }
    assert!(fixture.trace.take().is_empty());
    let records = fixture.records();
    assert_eq!(
        records
            .iter()
            .map(|row| (row.ledger_key.as_deref(), row.outcome))
            .collect::<Vec<_>>(),
        [
            (Some("HTTP POST /api/mcp/tools/schema"), Outcome::Match),
            (Some("HTTP POST /api/mcp/tools/schema"), Outcome::Diff),
        ],
        "the read tool's schema matches and the write tool's differs"
    );
    // The store that noted no lease above notes the one `/mcp` writes itself.
    let arguments = json!({"tool_name": READ});
    fixture.mcp("get_tool_schema", arguments).await;
    let entry = format!("{SERVER}:{READ}");
    assert_eq!(
        fixture.leases.take(),
        [("rust", json!({"session": CALLER_SESSION, "entry": entry}))]
    );
}

/// An unmarked API-key REST read of a Compare tool runs no policy, takes its caller context
/// from the endpoint as a Native call does, and runs both legs once in that context.
#[tokio::test]
async fn an_unmarked_rest_read_takes_the_caller_context_and_no_policy() {
    let fixture = Fixture::new().await;
    let body =
        json!({"server_name": SERVER, "tool_name": READ, "arguments": {"sample": "original"}});
    let (status, answer) = fixture
        .rest(Method::POST, "/api/mcp/tools/call", Some(body))
        .await;
    assert_eq!(status, 200);
    assert!(answer.to_string().contains("python answer"), "{answer}");
    let record = fixture.wait_for_record().await;
    let mut events = fixture.trace.take();
    let settled = events.len().min(2);
    events[settled..].sort_by_key(|(name, _)| *name == "complete");
    assert_eq!(
        events.iter().map(|(event, _)| *event).collect::<Vec<_>>(),
        ["context", "endpoint", "native", "complete"],
        "an unmarked Compare read takes the caller context and no policy"
    );
    assert_eq!(
        events[2].1,
        json!({"session": CALLER_SESSION, "project": CALLER_PROJECT, "sample": "original"})
    );
    assert_eq!(
        record.ledger_key.as_deref(),
        Some("HTTP POST /api/mcp/tools/call")
    );
    assert_eq!(record.outcome, Outcome::Diff);
}

/// A Compare read's native leg runs under the caller's principal, mapped as a Native call's
/// is. An API key reads as the operator on REST and on `/mcp`, so the leg agrees with
/// Python's answer; an agent bearer's leg has no principal.
#[tokio::test]
async fn the_compare_shadow_carries_the_callers_principal() {
    let fixture = Fixture::with_tool(PRINCIPAL).await;
    let body =
        json!({"server_name": SERVER, "tool_name": PRINCIPAL, "arguments": {"sample": "original"}});
    let (status, answer) = fixture
        .rest(Method::POST, "/api/mcp/tools/call", Some(body.clone()))
        .await;
    assert_eq!(status, 200, "{answer}");
    fixture.wait_for_records(1).await;
    fixture
        .mcp(
            "call_tool",
            json!({"tool_name": PRINCIPAL, "arguments": {"sample": "original"}}),
        )
        .await;
    let by_key = fixture.wait_for_records(2).await;
    assert_eq!(
        by_key
            .iter()
            .map(|row| (row.ledger_key.as_deref(), row.outcome))
            .collect::<Vec<_>>(),
        [
            (Some("HTTP POST /api/mcp/tools/call"), Outcome::Match),
            (Some("MCP HTTP gobby:call_tool"), Outcome::Match),
        ],
        "an API-key Compare read's native leg runs as the operator"
    );
    let (status, answer) = fixture
        .rest_as_agent(Method::POST, "/api/mcp/tools/call", Some(body))
        .await;
    assert_eq!(status, 200, "{answer}");
    fixture.wait_for_records(3).await;
    let principals: Vec<Value> = fixture
        .trace
        .take()
        .into_iter()
        .filter(|(event, _)| *event == "native")
        .map(|(_, handed)| handed["principal"].clone())
        .collect();
    assert_eq!(
        principals,
        [json!("operator"), json!("operator"), Value::Null],
        "an agent bearer's native leg has no principal"
    );
    // Each shadow runs only under an authorized scope, the one a carrier is minted from,
    // and is handed none: its read is no invocation a nested call may act for.
    assert_eq!(
        *fixture.callers.lock().unwrap(),
        [
            (
                Some(ToolCaller::ApiKey {
                    user_id: "user-1".into(),
                }),
                false
            ),
            (
                Some(ToolCaller::ApiKey {
                    user_id: "user-1".into(),
                }),
                false
            ),
            (
                Some(ToolCaller::Session {
                    session_id: AGENT_SESSION.into(),
                    user_id: None,
                    project_id: CALLER_PROJECT.into(),
                }),
                false
            ),
        ],
        "the Compare shadow gets no dispatch carrier on any entry"
    );
}
