//! Per-tool comparisons on the native gateway with an isolated compatibility endpoint.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::Method;
use axum::http::request::Parts;
use axum::routing::get;
use axum::{Router, extract::State, response::Response, routing::post};
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record};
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
use gobby_daemon::mcp::preflight::{Served, WorkerHandle};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::serve_proxy;
use gobby_daemon::mcp::surface::GatewayMount;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::mcp_intercept::{
    CALLER_PROJECT, CALLER_REF, CALLER_SESSION, FixedKey, Probe, SESSION, api_key_owner, auth,
    bearer_key, json_response, send,
};
use crate::mcp_rest::{AGENT_SESSION, EveryAgentLive, SIGNING_KEY, agent_bearer, credential_home};
use crate::mcp_runtime::{ContextHandles, no_node_name};

const SERVER: &str = "fixture-compare";
const KEY: &str = "fixture-compare-key";
const READ: &str = "read_sample";
const WRITE: &str = "write_sample";
const DEFAULT: &str = "default_sample";
/// A read-only tool whose answer is the principal it runs under.
const PRINCIPAL: &str = "principal_sample";

#[derive(Default)]
struct Trace(Mutex<Vec<(&'static str, Value)>>, bool);

impl Trace {
    fn push(&self, name: &'static str, value: Value) {
        self.0.lock().unwrap().push((name, value));
    }

    fn take(&self) -> Vec<(&'static str, Value)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Input {
    sample: String,
}

/// The fixture tools, with [`PRINCIPAL`] among them when the flag is set.
struct Family(Arc<Trace>, bool);

impl Family {
    /// The read-only tool that answers with the principal its handler is given.
    fn principal(&self) -> ToolDefinition {
        let trace = Arc::clone(&self.0);
        ToolDefinition::new(
            PRINCIPAL,
            "Native description.",
            move |context: ToolContext, _input: Input| {
                let trace = Arc::clone(&trace);
                async move {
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
            let trace = Arc::clone(&self.0);
            ToolDefinition::new(
                name,
                "Native description.",
                move |context: ToolContext, input: Input| {
                    let trace = Arc::clone(&trace);
                    async move {
                        trace.push("native", json!({"session": context.session_id, "project": context.project_id, "sample": input.sample}));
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
            ]
            .into_iter()
            .chain(self.1.then(|| self.principal()))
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

async fn endpoint_call(State(trace): State<Arc<Trace>>, bytes: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    trace.push("endpoint", request.clone());
    // Python's request principal reads an API key as the operator.
    let result = if request["tool_name"] == PRINCIPAL {
        json!({"principal": "operator"})
    } else {
        json!({"ok": "python answer"})
    };
    json_response(
        200,
        &json!({
            "compat": 1, "dispatched": true, "outcome_class": "executed", "result_type": "dict",
            "server_name": request["server_name"], "tool_name": request["tool_name"],
            "arguments": request["arguments"], "effective_session_id": CALLER_SESSION,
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
    /// Every schema request the stand-in served, Python's route and the endpoint's, in order.
    schemas: Arc<Trace>,
    tools: Arc<NativeTools>,
    state: FrontDoorState,
    _worker: ExchangeDriver,
    _endpoint: tokio::task::JoinHandle<()>,
    _status: watch::Sender<BackendStatus>,
    _credentials: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::built(false, false).await
    }

    async fn with_hanging_native(hangs: bool) -> Self {
        Self::built(hangs, false).await
    }

    /// The fixture with [`PRINCIPAL`] registered and compared too.
    async fn with_principal_tool() -> Self {
        Self::built(false, true).await
    }

    async fn built(hangs: bool, principal: bool) -> Self {
        let trace = Arc::new(Trace(Mutex::default(), hangs));
        let registry =
            ToolRegistry::new(vec![Box::new(Family(Arc::clone(&trace), principal))]).unwrap();
        let read_schema = registry.tool(SERVER, READ).unwrap().input_schema().clone();
        let schemas = Arc::new(Trace(Mutex::default(), false));
        let (python_schemas, endpoint_schemas) = (Arc::clone(&schemas), Arc::clone(&schemas));
        // One stand-in serves the endpoint and Python's own routes; the door relays to it.
        let router = Router::new()
            .route(COMPAT_CALL_PATH, post(endpoint_call))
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
                "/api/mcp/fixture-compare/tools",
                get(|| async { json_response(200, &listed()) }),
            )
            .route(
                "/api/mcp/tools",
                get(|| async { json_response(200, &listed_all()) }),
            )
            .route(
                "/api/mcp/tools/schema",
                post(move |bytes: Bytes| async move {
                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                    python_schemas.push("python", request.clone());
                    json_response(200, &python_schema(&request, &read_schema))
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
        let log = Arc::new(CompareLog::open(home.path()).unwrap());
        let compared = [READ, WRITE, DEFAULT]
            .into_iter()
            .chain(principal.then_some(PRINCIPAL));
        let table = BackendTable::new(
            compared.map(|tool| (ToolKey::new(SERVER, tool), Backend::Compare)),
            None,
        )
        .unwrap();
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
            schemas,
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
        arguments["server_name"] = json!(SERVER);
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
            .unwrap();
        serde_json::from_str::<Value>(event).unwrap()["result"].clone()
    }

    /// A REST request `method path` with JSON `body`, as an API key: its status and body.
    async fn rest(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let key = [("authorization", bearer_key())];
        self.rest_as(&key, method, path, body).await
    }

    /// The same request from the agent bearer bound to [`AGENT_SESSION`], with the identity
    /// headers the REST routes bind.
    async fn rest_as_agent(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let agent = [
            ("authorization", agent_bearer(&SIGNING_KEY)),
            ("x-gobby-session-id", AGENT_SESSION.to_owned()),
            ("x-gobby-caller-project-id", CALLER_PROJECT.to_owned()),
        ];
        self.rest_as(&agent, method, path, body).await
    }

    /// A REST request `method path` with JSON `body` and `headers`: its status and body.
    async fn rest_as(
        &self,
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
        let response = self
            .door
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

    fn records(&self) -> Vec<Record> {
        let file = self
            .home
            .path()
            .join("logs")
            .join(gobby_daemon::front_door::compare::LOG_FILE);
        std::fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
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
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the native leg records its outcome by the call deadline")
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
    let list = fixture.mcp("list_tools", json!({})).await;
    assert_eq!(list["structuredContent"], listed());
    assert!(fixture.trace.take().is_empty());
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
    let all = fixture.rest(Method::GET, "/api/mcp/tools", None).await;
    assert_eq!((one, all), ((200, listed()), (200, listed_all())));
    assert!(fixture.trace.take().is_empty());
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

/// The REST schema route answers Python's own schema as it stands and compares it with the
/// registered definition in the route's shape, under the route's own ledger key.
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
    for tool in [READ, WRITE] {
        let request = json!({"server_name": SERVER, "tool_name": tool});
        let answer = fixture
            .rest(Method::POST, "/api/mcp/tools/schema", Some(request.clone()))
            .await;
        assert_eq!(answer, (200, python_schema(&request, &read_schema)));
        // Python's route, which writes the call's one schema lease, is the only schema
        // request: the comparison reads its answer and sends no endpoint request of its own.
        assert_eq!(
            fixture.schemas.take(),
            [("python", request)],
            "one Python schema request per call"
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
    let fixture = Fixture::with_principal_tool().await;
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
}
