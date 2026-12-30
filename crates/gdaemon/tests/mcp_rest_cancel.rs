//! The cancel orderings on the REST call route, through the real front door, on a Native
//! tool, a Proxy tool and a Compare read.
//!
//! A cancel namespace is the caller's verified bound session, which only an agent bearer
//! carries. Three points meet a cancel, in this order on every backend: a read-only tombstone
//! check before the caller context is resolved, the same check once it is resolved and before
//! the policy pass, and the authoritative admit after the pass and before the dispatch. So
//! a cancel before the call, during context resolution or during the pass answers
//! `{cancelled: true}` and the call answers `CANCELLED` with nothing dispatched. A cancel of
//! a call already admitted answers `{cancelled: false}` and the call completes. A cancel
//! after completion leaves no tombstone, a reused id answers `DUPLICATE_CALL_ID`, and
//! another session's cancel touches only its own namespace. A call with no namespace or no
//! call id registers nothing.
//!
//! Each row counts, separately, the worker context requests, the op frames, the admits, the
//! Native effects and the endpoint sends. A Compare read's admitted call is one admit with
//! one effect on each leg. The admits of a call id are read from its namespace: an admitted
//! id is Completed, so admitting it again answers `DUPLICATE_CALL_ID`; a refused id is still
//! tombstoned and answers `CANCELLED`.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderValue, Method, Request};
use axum::response::Response;
use axum::routing::post;
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, LauncherScope};
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings, PooledClient};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::matrix::capability_allows;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::CompareLog;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::ExchangeDriver;
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::cancel::{Refused, Registry, Scope};
use gobby_daemon::mcp::compare::CompareBackend;
use gobby_daemon::mcp::compat_client::{COMPAT_CALL_PATH, CompatClient};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PostDispatch, PreDispatch};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{Preflight, WorkerHandle};
use gobby_daemon::mcp::rest::ContextBarrier;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::serve_proxy;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, watch};

use crate::common::rest_fixture::{
    AGENT_MACHINE, AGENT_SESSION, EveryAgentLive, SIGNING_KEY, credential_home, seed_agent_sessions,
};
use crate::fixture_database::ready_database;
use crate::mcp_intercept::{
    CALLER_PROJECT, FixedKey, FixtureSessions, auth, bearer_key, json_response,
};
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// The registry server: a Native tool and a read-only Compare tool.
const SERVER: &str = "fixture-rest-cancel";
const NATIVE_TOOL: &str = "native_tool";
const COMPARE_TOOL: &str = "compare_read";
/// A server the registry does not hold, so its tools are Proxy.
const REMOTE: &str = "fixture-rest-cancel-remote";
const REMOTE_TOOL: &str = "remote_tool";
/// The calling agent's session, and another agent's.
const SESSION_A: &str = AGENT_SESSION;
const SESSION_B: &str = "4b000000-0000-4000-8000-0000000000ac";
/// The project calls dispatch in. It names no stored project, so no metrics are written.
const DISPATCH: &str = "fixture-rest-cancel-dispatch";
const KEY: &str = "fixture-rest-cancel-key";
const CALL_PATH: &str = "/api/mcp/tools/call";
const CANCEL_PATH: &str = "/api/mcp/tools/cancel";

/// The backend a row's call reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Column {
    Native,
    Proxy,
    Compare,
}

const COLUMNS: [Column; 3] = [Column::Native, Column::Proxy, Column::Compare];

impl Column {
    fn target(self) -> (&'static str, &'static str) {
        match self {
            Self::Native => (SERVER, NATIVE_TOOL),
            Self::Proxy => (REMOTE, REMOTE_TOOL),
            Self::Compare => (SERVER, COMPARE_TOOL),
        }
    }

    fn worker_contexts(self) -> usize {
        usize::from(self != Self::Native)
    }

    /// The Native effects and endpoint sends of one admitted call.
    fn admitted(self) -> (usize, usize) {
        match self {
            Self::Native => (1, 0),
            Self::Proxy => (0, 1),
            Self::Compare => (1, 1),
        }
    }
}

/// A point a fixture stops at, once armed, until released.
#[derive(Default)]
pub(crate) struct Park {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl Park {
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Stops here when armed, after signalling that it was reached.
    pub(crate) async fn pass(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }

    pub(crate) async fn reached(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("the call reaches the armed point within five seconds");
    }

    pub(crate) fn open(&self) {
        self.release.notify_one();
    }
}

/// The fixture's counters and parks.
#[derive(Default)]
struct Shared {
    contexts: AtomicUsize,
    ops: AtomicUsize,
    effects: AtomicUsize,
    sends: AtomicUsize,
    /// Inside context resolution, after the endpoint's reply and before it is read.
    context: Park,
    /// Inside the policy op, before it answers.
    op: Park,
    /// Inside the Native tool's dispatch.
    native: Park,
    /// Inside the endpoint's call, before it answers.
    send: Park,
    after: Park,
    /// Notified by each Compare native leg.
    shadowed: Notify,
    /// Notified by each call's post-dispatch hook.
    completed: Notify,
    /// Whether the endpoint's calls answer an argument error carrying the tool's schema.
    refuses: AtomicBool,
    /// Notified by each schema lease written.
    leased: Notify,
}

/// The counters a row asserts: context requests, op frames, Native effects, endpoint sends.
type Counts = (usize, usize, usize, usize);

impl Shared {
    fn counts(&self) -> Counts {
        (
            self.contexts.load(Ordering::SeqCst),
            self.ops.load(Ordering::SeqCst),
            self.effects.load(Ordering::SeqCst),
            self.sends.load(Ordering::SeqCst),
        )
    }
}

struct Hook(Arc<Shared>);

impl PostDispatch for Hook {
    fn after<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
        _result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {
            self.0.after.pass().await;
            self.0.completed.notify_one();
        })
    }
}

impl LeaseStore for Hook {
    fn append<'a>(
        &'a self,
        _session_id: &'a str,
        _entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async {
            self.0.leased.notify_one();
            Ok(())
        })
    }
}

struct Barrier(Arc<Shared>);

impl ContextBarrier for Barrier {
    fn hold_context(&self) -> BoxFut<'_, ()> {
        Box::pin(self.0.context.pass())
    }
}

struct Family(Arc<Shared>);

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let native = Arc::clone(&self.0);
        let compare = Arc::clone(&self.0);
        ToolServer::new(
            SERVER,
            "REST cancel fixtures",
            vec![
                ToolDefinition::new(
                    NATIVE_TOOL,
                    "A Native fixture tool.",
                    move |_context: ToolContext, _arguments: Value| {
                        let shared = Arc::clone(&native);
                        async move {
                            shared.effects.fetch_add(1, Ordering::SeqCst);
                            shared.native.pass().await;
                            Ok(json!({"success": true, "via": "native"}))
                        }
                    },
                ),
                ToolDefinition::new(
                    COMPARE_TOOL,
                    "A Compare fixture read.",
                    move |_context: ToolContext, _arguments: Value| {
                        let shared = Arc::clone(&compare);
                        async move {
                            shared.effects.fetch_add(1, Ordering::SeqCst);
                            shared.shadowed.notify_one();
                            Ok(json!({"success": true, "via": "native"}))
                        }
                    },
                )
                .read_only(true),
            ],
        )
    }
}

/// The scripted worker: each op frame is counted and passes the op park, and every call is
/// allowed as asked, in the calling agent's session.
struct Worker(Arc<Shared>);

impl WorkerChannel for Worker {
    async fn exchange(&mut self, bytes: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(bytes).map_err(|_| ChannelError)?;
        let request = &frame["body"]["params"]["request"];
        self.0.ops.fetch_add(1, Ordering::SeqCst);
        self.0.op.pass().await;
        let mut result = json!({
            "decision": "allow", "outcome_class": "allowed",
            "server_name": request["server_name"], "tool_name": request["tool_name"],
            "arguments": request["arguments"], "effective_session_id": SESSION_A,
            "project_id": CALLER_PROJECT, "dispatch_project_id": DISPATCH,
        });
        if request["tool_name"] != NATIVE_TOOL {
            result["ticket"] = json!("fixture-rest-cancel-ticket");
        }
        serde_json::to_vec(&json!({
            "protocol_version": 1, "operation_id": frame["operation_id"],
            "generation": frame["generation"], "result": result,
        }))
        .map_err(|_| ChannelError)
    }
}

async fn endpoint_context(State(shared): State<Arc<Shared>>) -> Response {
    shared.contexts.fetch_add(1, Ordering::SeqCst);
    json_response(
        200,
        &json!({
            "compat": 1, "session_id": SESSION_A, "project_id": CALLER_PROJECT,
            "dispatch_project_id": DISPATCH,
        }),
    )
}

async fn endpoint_call(State(shared): State<Arc<Shared>>, bytes: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    shared.sends.fetch_add(1, Ordering::SeqCst);
    shared.send.pass().await;
    let session = match request.get("decided") {
        Some(decided) => decided["session_id"].clone(),
        None => json!(SESSION_A),
    };
    let result = if shared.refuses.load(Ordering::SeqCst) {
        json!({
            "success": false, "error": "fixture refusal", "error_code": "INVALID_ARGUMENTS",
            "schema": {"type": "object"},
        })
    } else {
        json!({"success": true, "via": "python"})
    };
    json_response(
        200,
        &json!({
            "compat": 1, "dispatched": true, "outcome_class": "executed", "result_type": "dict",
            "server_name": request["server_name"], "tool_name": request["tool_name"],
            "arguments": request["arguments"], "effective_session_id": session,
            "project_id": DISPATCH, "result": result,
        }),
    )
}

/// Who sends a request.
#[derive(Clone, Copy)]
enum Who {
    /// The agent bearer bound to [`SESSION_A`].
    AgentA,
    WrappedAgentA,
    /// The agent bearer bound to [`SESSION_B`].
    AgentB,
    /// An API key, which carries no bound session.
    ApiKey,
}

impl Who {
    fn headers(self) -> Vec<(&'static str, String)> {
        let agent = |session: &str| {
            let token = mint_agent_token(
                &SIGNING_KEY,
                &AgentTokenClaims {
                    session_id: session,
                    project_id: CALLER_PROJECT,
                    machine_id: AGENT_MACHINE,
                    iat: 1_700_000_000,
                    exp: 4_000_000_000,
                    agent_run_id: None,
                    managed_execution_id: None,
                    kind: Some("session"),
                },
            );
            vec![
                ("authorization", format!("Bearer {token}")),
                ("x-gobby-session-id", session.to_owned()),
                ("x-gobby-caller-project-id", CALLER_PROJECT.to_owned()),
            ]
        };
        match self {
            Self::AgentA => agent(SESSION_A),
            Self::WrappedAgentA => {
                let mut headers = agent(SESSION_A);
                headers.push(("x-gobby-mcp-wrapper-protocol-version", "1".to_owned()));
                headers
            }
            Self::AgentB => agent(SESSION_B),
            Self::ApiKey => vec![("authorization", bearer_key())],
        }
    }
}

struct Fixture {
    door: FrontDoor,
    shared: Arc<Shared>,
    registry: Arc<Registry>,
    _home: tempfile::TempDir,
    _credentials: tempfile::TempDir,
    _worker: ExchangeDriver,
    _endpoint: tokio::task::JoinHandle<()>,
    _status: watch::Sender<BackendStatus>,
    pool: Arc<Pool>,
    _database: RunDatabase,
}

impl Fixture {
    async fn new() -> Arc<Self> {
        let shared = Arc::new(Shared::default());
        let router = Router::new()
            .route(
                "/api/internal/mcp-compat/tools/context",
                post(endpoint_context),
            )
            .route(COMPAT_CALL_PATH, post(endpoint_call))
            .fallback(|| async { json_response(200, &json!({})) })
            .with_state(Arc::clone(&shared));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let secret =
            Arc::new(AuthState::new("fixture-secret".into(), None, Default::default()).unwrap());
        let client = CompatClient::new(
            InternalCaller::new(FrontDoorState::new(address, BackendState::Down, secret)),
            16 * 1024 * 1024,
            2,
        );
        let (retire, _retired) = mpsc::unbounded_channel();
        let (worker, exchange) = ExchangeDriver::spawn(
            Worker(Arc::clone(&shared)),
            WorkerSession::new(1).unwrap(),
            retire,
        );
        let (_publish, current) = watch::channel(Some(exchange));
        let policy = Arc::new(Preflight::new(WorkerHandle::new(current.clone())));
        let table = BackendTable::new(
            [
                (ToolKey::new(SERVER, NATIVE_TOOL), Backend::Native),
                (ToolKey::new(SERVER, COMPARE_TOOL), Backend::Compare),
            ],
            Some(policy as Arc<dyn PreDispatch>),
        )
        .unwrap();
        let registry = ToolRegistry::new(vec![Box::new(Family(Arc::clone(&shared)))]).unwrap();
        let home = tempfile::tempdir().unwrap();
        let log = Arc::new(CompareLog::open(home.path()).unwrap());
        let tools = NativeTools::new(registry, table, Arc::new(FixtureSessions))
            .with_proxy(serve_proxy(WorkerHandle::new(current), client))
            .with_compare(CompareBackend::new(log))
            .with_leases(Arc::new(Leases::new(Arc::new(Hook(Arc::clone(&shared))))))
            .with_post_dispatch(Arc::new(Hook(Arc::clone(&shared))));
        let mut extensions = Extensions::new();
        extensions.insert(tools);
        extensions.insert(Arc::new(Barrier(Arc::clone(&shared))) as Arc<dyn ContextBarrier>);
        let database = tokio::task::spawn_blocking(ready_database)
            .await
            .expect("the database setup task completes")
            .expect("a migrated run database");
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    application_name: "gobby-gdaemon-rest-cancel-test".into(),
                    max_size: 4,
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap(),
        );
        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'fixture-caller')",
                &[&CALLER_PROJECT],
            )
            .await
            .unwrap();
        seed_agent_sessions(&pool, &[SESSION_A, SESSION_B])
            .await
            .unwrap();
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        handles.serve_pool = Some(Arc::clone(&pool));
        let context = handles
            .install(extensions, GatewayMount::Native, no_node_name())
            .await;
        let registry = Arc::clone(
            context
                .extension::<NativeRuntime>()
                .unwrap()
                .cancel()
                .unwrap(),
        );
        let credentials = credential_home();
        let state = FrontDoorState {
            context: Arc::new(context),
            ..FrontDoorState::new(address, BackendState::Down, auth(Arc::new(FixedKey(KEY))))
        }
        .with_credential_home(credentials.path().to_owned())
        .with_agent_authority(Arc::new(EveryAgentLive));
        let routes = RouteTable::new(
            &GatewayMount::Native.families(FAMILIES),
            &BTreeMap::new(),
            &state,
        );
        Arc::new(Self {
            door: FrontDoor::new(state, routes),
            shared,
            registry,
            _home: home,
            _credentials: credentials,
            _worker: worker,
            _endpoint: endpoint,
            _status: status,
            pool,
            _database: database,
        })
    }

    async fn send(&self, who: Who, path: &str, body: &Value, call_id: Option<&str>) -> Value {
        let call_id = call_id.map(|call_id| HeaderValue::from_str(call_id).unwrap());
        let (status, answer) = self.answer(who, path, body, call_id).await;
        assert_eq!(status, 200, "{path} answers 200: {answer}");
        answer
    }

    /// The status and the JSON body `who` gets for `body` sent to `path`.
    async fn answer(
        &self,
        who: Who,
        path: &str,
        body: &Value,
        call_id: Option<HeaderValue>,
    ) -> (u16, Value) {
        let text = body.to_string();
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("host", "127.0.0.1:60887")
            .header("content-type", "application/json")
            .header("content-length", text.len());
        for (name, value) in who.headers() {
            request = request.header(name, value);
        }
        if let Some(call_id) = call_id {
            request = request.header("x-gobby-call-id", call_id);
        }
        let response = self
            .door
            .handle(
                request.body(Body::from(text)).unwrap(),
                "127.0.0.1:4000".parse().unwrap(),
                false,
            )
            .await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// `who` calls `column`'s tool, with `call_id` when given.
    async fn call(&self, who: Who, column: Column, call_id: Option<&str>) -> Value {
        let (server, tool) = column.target();
        let body = json!({"server_name": server, "tool_name": tool, "arguments": {}});
        self.send(who, CALL_PATH, &body, call_id).await
    }

    /// The same call on its own task.
    fn spawn_call(
        self: &Arc<Self>,
        who: Who,
        column: Column,
        call_id: &'static str,
    ) -> tokio::task::JoinHandle<Value> {
        let fixture = Arc::clone(self);
        tokio::spawn(async move { fixture.call(who, column, Some(call_id)).await })
    }

    /// Suspend the Native caller query without parking admission or the worker.
    async fn lock_native_context(&self) -> PooledClient {
        let client = self.pool.get().await.unwrap();
        client
            .batch_execute("BEGIN; LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        client
    }

    async fn wait_for_native_context(&self) {
        let observer = self.pool.get().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
                           AND relation = 'sessions'::regclass AND NOT granted)",
                        &[],
                    )
                    .await
                    .unwrap()
                    .get::<_, bool>(0);
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the Native caller query waits on the fixture lock");
    }

    /// `who` cancels `call_id`: the cancel route's answer.
    async fn cancel(&self, who: Who, call_id: &str) -> Value {
        self.send(who, CANCEL_PATH, &json!({"call_id": call_id}), None)
            .await
    }

    /// The park the dispatch of `column` passes: the Native handler's, or the endpoint's
    /// send, which is a Compare read's first leg.
    fn dispatch_park(&self, column: Column) -> &Park {
        match column {
            Column::Native => &self.shared.native,
            Column::Proxy | Column::Compare => &self.shared.send,
        }
    }

    /// Waits for a Compare read's native leg, which runs once Python's answer is served.
    async fn settle(&self, column: Column) {
        if column == Column::Compare {
            tokio::time::timeout(Duration::from_secs(5), self.shared.shadowed.notified())
                .await
                .expect("the Compare native leg runs within five seconds");
        }
    }

    /// How many admits `call_id` took in [`SESSION_A`]'s namespace: one when it is
    /// Completed, none when it is still tombstoned. Run last for an id: an unknown id would
    /// be admitted here.
    fn admits(&self, call_id: &str) -> usize {
        match self
            .registry
            .admit(Some(&Scope::new(SESSION_A)), Some(call_id))
        {
            Err(Refused::DuplicateCallId) => 1,
            Err(Refused::Cancelled) => 0,
            Ok(_) => panic!("{call_id} was never seen in the caller's namespace"),
        }
    }
}

/// The counters `after` moved past `before`.
fn delta(before: Counts, after: Counts) -> Counts {
    (
        after.0 - before.0,
        after.1 - before.1,
        after.2 - before.2,
        after.3 - before.3,
    )
}

/// The REST answer of a call to `column` refused for `refused`.
fn refused(column: Column, refused: Refused) -> Value {
    let (server, tool) = column.target();
    refused.payload(server, tool)
}

fn cancelled(answer: bool) -> Value {
    json!({"cancelled": answer})
}

/// An agent call with a fresh id, which its own namespace tombstoned first, answers
/// `CANCELLED` at the check before context resolution: no context request, no op frame, no
/// admit and no effect.
#[tokio::test]
async fn c_a_a_cancel_before_the_call_refuses_it_before_its_context() {
    let fixture = Fixture::new().await;
    for (column, id) in COLUMNS
        .into_iter()
        .zip(["a-native", "a-proxy", "a-compare"])
    {
        assert_eq!(fixture.cancel(Who::AgentA, id).await, cancelled(true));
        let before = fixture.shared.counts();
        let answer = fixture.call(Who::AgentA, column, Some(id)).await;
        assert_eq!(answer, refused(column, Refused::Cancelled), "{column:?}");
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (0, 0, 0, 0),
            "{column:?}"
        );
        assert_eq!(fixture.admits(id), 0, "{column:?}");
    }
}

/// A cancel that lands while the call is inside context resolution is seen once the context
/// is resolved and before the pass. Proxy and Compare ask the worker for context. None
/// reaches the op frame or admit.
#[tokio::test]
async fn c_b_a_cancel_during_context_resolution_refuses_it_before_the_pass() {
    let fixture = Fixture::new().await;
    for (column, id) in COLUMNS
        .into_iter()
        .zip(["b-native", "b-proxy", "b-compare"])
    {
        let before = fixture.shared.counts();
        let native_lock = if column == Column::Native {
            Some(fixture.lock_native_context().await)
        } else {
            fixture.shared.context.arm();
            None
        };
        let call = fixture.spawn_call(Who::AgentA, column, id);
        if native_lock.is_some() {
            fixture.wait_for_native_context().await;
        } else {
            fixture.shared.context.reached().await;
        }
        assert_eq!(fixture.cancel(Who::AgentA, id).await, cancelled(true));
        if let Some(client) = native_lock {
            client.batch_execute("ROLLBACK").await.unwrap();
        } else {
            fixture.shared.context.open();
        }
        let answer = call.await.unwrap();
        assert_eq!(answer, refused(column, Refused::Cancelled), "{column:?}");
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (column.worker_contexts(), 0, 0, 0),
            "{column:?}"
        );
        assert_eq!(fixture.admits(id), 0, "{column:?}");
    }
}

#[tokio::test]
async fn wrapper_gets_a_typed_deadline_before_context_can_authorize_dispatch() {
    let fixture = Fixture::new().await;
    let id = "4b000000-0000-4000-8000-0000000000b1";
    let before = fixture.shared.counts();
    let client = fixture.lock_native_context().await;
    let mut call = fixture.spawn_call(Who::WrappedAgentA, Column::Native, id);
    fixture.wait_for_native_context().await;

    tokio::time::pause();
    let reply = tokio::time::timeout(Duration::from_secs(29), &mut call).await;
    tokio::time::resume();
    client.batch_execute("ROLLBACK").await.unwrap();
    let answer = reply
        .expect("the gateway must answer before the 30-second wrapper timeout")
        .expect("the gateway call must complete");

    assert_eq!(answer["error_code"], "DEADLINE_EXCEEDED", "{answer}");
    assert_eq!(delta(before, fixture.shared.counts()), (0, 0, 0, 0));
    assert_eq!(fixture.admits(id), 0);
}

#[tokio::test]
async fn wrapper_gets_a_typed_deadline_while_before_policy_is_held() {
    let fixture = Fixture::new().await;
    let id = "4b000000-0000-4000-8000-0000000000b3";
    let before = fixture.shared.counts();
    fixture.shared.op.arm();
    let mut call = fixture.spawn_call(Who::WrappedAgentA, Column::Native, id);
    fixture.shared.op.reached().await;

    tokio::time::pause();
    let reply = tokio::time::timeout(Duration::from_secs(29), &mut call).await;
    tokio::time::resume();
    fixture.shared.op.open();
    let answer = reply
        .expect("the gateway must answer before the 30-second wrapper timeout")
        .expect("the gateway call must complete");

    assert_eq!(answer["error_code"], "DEADLINE_EXCEEDED", "{answer}");
    assert_eq!(delta(before, fixture.shared.counts()), (0, 1, 0, 0));
    assert_eq!(fixture.admits(id), 0);
}

#[tokio::test]
async fn wrapper_gets_dispatch_unknown_while_an_admitted_handler_finishes_once() {
    let fixture = Fixture::new().await;
    let id = "4b000000-0000-4000-8000-0000000000b2";
    let before = fixture.shared.counts();
    let handler = fixture.dispatch_park(Column::Native);
    handler.arm();
    let mut call = fixture.spawn_call(Who::WrappedAgentA, Column::Native, id);
    handler.reached().await;

    tokio::time::pause();
    let reply = tokio::time::timeout(Duration::from_secs(29), &mut call).await;
    tokio::time::resume();
    handler.open();
    let answer = reply
        .expect("the gateway must answer before the 30-second wrapper timeout")
        .expect("the gateway call must complete");

    assert_eq!(answer["error_code"], "DISPATCH_UNKNOWN", "{answer}");
    tokio::time::timeout(Duration::from_secs(5), fixture.shared.completed.notified())
        .await
        .expect("the admitted handler must finish after the reply deadline");
    assert_eq!(delta(before, fixture.shared.counts()), (0, 1, 1, 0));
    assert_eq!(fixture.admits(id), 1);
}

#[derive(Clone, Default)]
struct TimingLog(Arc<Mutex<Vec<u8>>>);

impl Write for TimingLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn observe_dispatch_timing(
    column: Column,
    id: &'static str,
    active_phase: &str,
    absent_phase: &str,
) -> f64 {
    let fixture = Fixture::new().await;
    let logs = TimingLog::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);

    let parked = fixture.dispatch_park(column);
    parked.arm();
    let (server, tool) = column.target();
    // The Native fixture registers no parameters. The Proxy fixture accepts
    // the sentinel so the test can verify that argument data stays out of logs.
    let arguments = if column == Column::Proxy {
        json!({"input": "fixture-private-argument"})
    } else {
        json!({})
    };
    let request = json!({
        "server_name": server,
        "tool_name": tool,
        "arguments": arguments,
    });
    let owner = Arc::clone(&fixture);
    let mut call = tokio::spawn(async move {
        owner
            .send(Who::WrappedAgentA, CALL_PATH, &request, Some(id))
            .await
    });
    tokio::select! {
        () = parked.reached() => {}
        early = &mut call => {
            let error_code = early
                .expect("the gateway call must not panic")
                .get("error_code")
                .cloned();
            panic!("the gateway replied before reaching the fixture delay: {error_code:?}");
        }
    }

    tokio::time::pause();
    let reply = tokio::time::timeout(Duration::from_secs(29), &mut call).await;
    tokio::time::resume();
    parked.open();
    let reply = reply
        .expect("the gateway must reply before the wrapper timeout")
        .expect("the gateway call must complete");
    assert_eq!(reply["error_code"], "DISPATCH_UNKNOWN", "{reply}");
    assert_eq!(fixture.admits(id), 1);

    let bytes = logs.0.lock().unwrap();
    let log = std::str::from_utf8(&bytes).unwrap();
    let records: Vec<_> = log
        .lines()
        .filter(|line| line.contains("MCP request timing") && line.contains(id))
        .collect();
    let [record] = records.as_slice() else {
        panic!("expected one timing record for the admitted call, saw {records:?}");
    };
    let millis = |field: &str| {
        record
            .split_once(&format!("{field}=Some("))
            .and_then(|(_, value)| value.split_once(')'))
            .and_then(|(value, _)| value.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("dispatch timing must include {field}: {record}"))
    };
    let dispatch = millis(active_phase);
    assert!(millis("dispatch_queue_ms") < dispatch);
    assert!(record.contains(&format!("{absent_phase}=None")), "{record}");
    assert!(
        record.contains(&format!("server_name={server}")),
        "{record}"
    );
    assert!(record.contains(&format!("tool_name={tool}")), "{record}");
    assert!(!record.contains("fixture-private-argument"), "{record}");
    dispatch
}

#[tokio::test]
async fn dispatch_timing_separates_native_handler_from_queue() {
    let duration = observe_dispatch_timing(
        Column::Native,
        "4b000000-0000-4000-8000-0000000000c1",
        "native_handler_ms",
        "proxy_response_ms",
    )
    .await;
    assert!(
        duration >= 25_000.0,
        "the delayed native handler was {duration} ms"
    );
}

#[tokio::test]
async fn dispatch_timing_separates_proxy_response_from_queue() {
    let duration = observe_dispatch_timing(
        Column::Proxy,
        "4b000000-0000-4000-8000-0000000000c2",
        "proxy_response_ms",
        "native_handler_ms",
    )
    .await;
    assert!(
        duration >= 25_000.0,
        "the delayed proxy response was {duration} ms"
    );
}

#[tokio::test]
async fn wrapper_gets_the_known_handler_result_while_completion_is_held() {
    let fixture = Fixture::new().await;
    let id = "4b000000-0000-4000-8000-0000000000b4";
    let before = fixture.shared.counts();
    fixture.shared.after.arm();
    let mut call = fixture.spawn_call(Who::WrappedAgentA, Column::Native, id);
    fixture.shared.after.reached().await;

    tokio::time::pause();
    let reply = tokio::time::timeout(Duration::from_secs(29), &mut call).await;
    tokio::time::resume();
    fixture.shared.after.open();
    let answer = reply
        .expect("the gateway must answer before the 30-second wrapper timeout")
        .expect("the gateway call must complete");

    assert_eq!(answer["success"], true, "{answer}");
    tokio::time::timeout(Duration::from_secs(5), fixture.shared.completed.notified())
        .await
        .expect("the held completion must finish after its release");
    assert_eq!(delta(before, fixture.shared.counts()), (0, 1, 1, 0));
    assert_eq!(fixture.admits(id), 1);
}

/// A cancel that lands during the policy pass is refused by the admit: one context request,
/// one op frame, no admit and no effect.
#[tokio::test]
async fn c_c_a_cancel_during_the_pass_is_refused_by_the_admit() {
    let fixture = Fixture::new().await;
    for (column, id) in COLUMNS
        .into_iter()
        .zip(["c-native", "c-proxy", "c-compare"])
    {
        let before = fixture.shared.counts();
        fixture.shared.op.arm();
        let call = fixture.spawn_call(Who::AgentA, column, id);
        fixture.shared.op.reached().await;
        assert_eq!(fixture.cancel(Who::AgentA, id).await, cancelled(true));
        fixture.shared.op.open();
        let answer = call.await.unwrap();
        assert_eq!(answer, refused(column, Refused::Cancelled), "{column:?}");
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (column.worker_contexts(), 1, 0, 0),
            "{column:?}"
        );
        assert_eq!(fixture.admits(id), 0, "{column:?}");
    }
}

/// A cancel of a call already admitted answers false and the call completes as one
/// admitted call.
#[tokio::test]
async fn c_d_a_cancel_of_a_running_call_answers_false_and_it_completes() {
    let fixture = Fixture::new().await;
    for (column, id) in COLUMNS
        .into_iter()
        .zip(["d-native", "d-proxy", "d-compare"])
    {
        let before = fixture.shared.counts();
        let park = fixture.dispatch_park(column);
        park.arm();
        let call = fixture.spawn_call(Who::AgentA, column, id);
        park.reached().await;
        assert_eq!(fixture.cancel(Who::AgentA, id).await, cancelled(false));
        park.open();
        let answer = call.await.unwrap();
        assert_eq!(answer["success"], true, "{column:?}: {answer}");
        fixture.settle(column).await;
        let (effects, sends) = column.admitted();
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (column.worker_contexts(), 1, effects, sends),
            "{column:?}"
        );
        assert_eq!(fixture.admits(id), 1, "{column:?}");
    }
}

/// A call whose connection drops while its backend runs it still finishes: its
/// post-dispatch hook runs, the schema lease the endpoint's argument error unlocks is
/// written, and its id is Completed.
#[tokio::test]
async fn a_call_outlives_its_dropped_connection() {
    let within = Duration::from_secs(5);
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for column in COLUMNS {
        let fixture = Fixture::new().await;
        let shared = &fixture.shared;
        let proxied = column != Column::Native;
        shared.refuses.store(true, Ordering::SeqCst);
        let before = shared.counts();
        let park = fixture.dispatch_park(column);
        park.arm();
        let call = fixture.spawn_call(Who::AgentA, column, "dropped");
        park.reached().await;
        call.abort();
        let dropped = call.await.is_err_and(|error| error.is_cancelled());
        park.open();
        let completed = tokio::time::timeout(within, shared.completed.notified())
            .await
            .is_ok();
        let leased = proxied
            && tokio::time::timeout(within, shared.leased.notified())
                .await
                .is_ok();
        if completed {
            fixture.settle(column).await;
        }
        observed.push((
            (column, dropped, completed, leased),
            delta(before, shared.counts()),
            fixture.admits("dropped"),
        ));
        let (effects, sends) = column.admitted();
        wanted.push((
            (column, true, true, proxied),
            (column.worker_contexts(), 1, effects, sends),
            1,
        ));
    }
    assert_eq!(observed, wanted);
}

/// A call id header that is not readable text is refused before anything runs. Read as no
/// id, the call would run while a cancel naming it answers that it never will.
#[tokio::test]
async fn an_unreadable_call_id_is_refused() {
    let fixture = Fixture::new().await;
    let before = fixture.shared.counts();
    for column in COLUMNS {
        let (server, tool) = column.target();
        let wrapped = json!({"server_name": server, "tool_name": tool, "arguments": {}});
        let per_tool = format!("/api/mcp/{server}/tools/{tool}");
        for (path, body) in [(CALL_PATH, &wrapped), (per_tool.as_str(), &json!({}))] {
            let unreadable = HeaderValue::from_bytes("caf\u{e9}".as_bytes()).unwrap();
            assert_eq!(
                fixture
                    .answer(Who::AgentA, path, body, Some(unreadable))
                    .await,
                (
                    400,
                    json!({"detail": {"success": false, "error": "Invalid x-gobby-call-id header"}})
                ),
                "{column:?} {path}"
            );
        }
    }
    assert_eq!(delta(before, fixture.shared.counts()), (0, 0, 0, 0));
}

/// A cancel after the call answered finds it Completed: it answers false and leaves no
/// tombstone, and a next call with a fresh id is one admitted call.
#[tokio::test]
async fn c_e_a_late_cancel_leaves_no_tombstone() {
    let fixture = Fixture::new().await;
    let ids = [
        ("e-native", "e-native-next"),
        ("e-proxy", "e-proxy-next"),
        ("e-compare", "e-compare-next"),
    ];
    let scope = Scope::new(SESSION_A);
    for (column, (id, next)) in COLUMNS.into_iter().zip(ids) {
        let (effects, sends) = column.admitted();
        for call_id in [id, next] {
            let before = fixture.shared.counts();
            let answer = fixture.call(Who::AgentA, column, Some(call_id)).await;
            assert_eq!(answer["success"], true, "{column:?}: {answer}");
            fixture.settle(column).await;
            assert_eq!(
                delta(before, fixture.shared.counts()),
                (column.worker_contexts(), 1, effects, sends),
                "{column:?}"
            );
            if call_id == id {
                assert_eq!(fixture.cancel(Who::AgentA, id).await, cancelled(false));
                assert!(
                    !fixture.registry.is_tombstoned(Some(&scope), id),
                    "{column:?}"
                );
            }
        }
        assert_eq!(
            (fixture.admits(id), fixture.admits(next)),
            (1, 1),
            "{column:?}"
        );
    }
}

/// A reused id, while the first call runs and after it completed, answers
/// `DUPLICATE_CALL_ID` and dispatches nothing: one admitted call in all, from the first.
#[tokio::test]
async fn c_f_a_reused_id_is_refused_while_running_and_after_completion() {
    let fixture = Fixture::new().await;
    let ids = [
        ("f-native-done", "f-native-running"),
        ("f-proxy-done", "f-proxy-running"),
        ("f-compare-done", "f-compare-running"),
    ];
    for (column, (done, running)) in COLUMNS.into_iter().zip(ids) {
        let (effects, sends) = column.admitted();
        let duplicate = refused(column, Refused::DuplicateCallId);

        let before = fixture.shared.counts();
        let first = fixture.call(Who::AgentA, column, Some(done)).await;
        assert_eq!(first["success"], true, "{column:?}: {first}");
        fixture.settle(column).await;
        let second = fixture.call(Who::AgentA, column, Some(done)).await;
        assert_eq!(second, duplicate, "{column:?} after completion");
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (2 * column.worker_contexts(), 2, effects, sends),
            "{column:?}"
        );

        let before = fixture.shared.counts();
        let park = fixture.dispatch_park(column);
        park.arm();
        let call = fixture.spawn_call(Who::AgentA, column, running);
        park.reached().await;
        let second = fixture.call(Who::AgentA, column, Some(running)).await;
        assert_eq!(second, duplicate, "{column:?} while running");
        park.open();
        let first = call.await.unwrap();
        assert_eq!(first["success"], true, "{column:?}: {first}");
        fixture.settle(column).await;
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (2 * column.worker_contexts(), 2, effects, sends),
            "{column:?}"
        );
        assert_eq!(
            (fixture.admits(done), fixture.admits(running)),
            (1, 1),
            "{column:?}"
        );
    }
}

/// Another session's cancel of a fresh id answers true, before this call and while it
/// runs, because the id is tombstoned in that namespace only: this call completes as one
/// admitted call.
#[tokio::test]
async fn c_g_another_sessions_cancel_touches_only_its_own_namespace() {
    let fixture = Fixture::new().await;
    let ids = [
        ("g1-native", "g2-native"),
        ("g1-proxy", "g2-proxy"),
        ("g1-compare", "g2-compare"),
    ];
    for (column, (before_call, while_running)) in COLUMNS.into_iter().zip(ids) {
        let (effects, sends) = column.admitted();

        let before = fixture.shared.counts();
        assert_eq!(
            fixture.cancel(Who::AgentB, before_call).await,
            cancelled(true)
        );
        let answer = fixture.call(Who::AgentA, column, Some(before_call)).await;
        assert_eq!(answer["success"], true, "{column:?}: {answer}");
        fixture.settle(column).await;
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (column.worker_contexts(), 1, effects, sends),
            "{column:?}"
        );

        let before = fixture.shared.counts();
        let park = fixture.dispatch_park(column);
        park.arm();
        let call = fixture.spawn_call(Who::AgentA, column, while_running);
        park.reached().await;
        assert_eq!(
            fixture.cancel(Who::AgentB, while_running).await,
            cancelled(true)
        );
        park.open();
        let answer = call.await.unwrap();
        assert_eq!(answer["success"], true, "{column:?}: {answer}");
        fixture.settle(column).await;
        assert_eq!(
            delta(before, fixture.shared.counts()),
            (column.worker_contexts(), 1, effects, sends),
            "{column:?}"
        );
        assert_eq!(
            (fixture.admits(before_call), fixture.admits(while_running)),
            (1, 1),
            "{column:?}"
        );
    }
}

/// A caller with no bound session, and an agent call with no call id, are dispatched once
/// and register nothing. The API key's unmarked call runs no op.
#[tokio::test]
async fn c_h_a_call_with_no_namespace_or_no_id_registers_nothing() {
    let fixture = Fixture::new().await;
    assert_eq!(fixture.registry.buckets(), 0);
    for column in COLUMNS {
        let (effects, sends) = column.admitted();
        for (who, call_id, ops) in [(Who::ApiKey, Some("h-key"), 0), (Who::AgentA, None, 1)] {
            let before = fixture.shared.counts();
            let answer = fixture.call(who, column, call_id).await;
            assert_eq!(answer["success"], true, "{column:?}: {answer}");
            fixture.settle(column).await;
            let contexts = if ops == 0 {
                1
            } else {
                column.worker_contexts()
            };
            assert_eq!(
                delta(before, fixture.shared.counts()),
                (contexts, ops, effects, sends),
                "{column:?}"
            );
            assert_eq!(
                fixture.registry.buckets(),
                0,
                "{column:?}: no namespace holds an entry"
            );
        }
    }
}

/// One caller of each class, with every optional binding set, so a class that could carry a
/// session carries one here.
fn every_caller_class() -> Vec<Caller> {
    let agent = AgentClaims {
        kind: "session".into(),
        session_id: AGENT_SESSION.into(),
        project_id: CALLER_PROJECT.into(),
        machine_id: "machine".into(),
        agent_run_id: Some("run".into()),
        managed_execution_id: Some("execution".into()),
        iat: 0,
        exp: i64::MAX,
    };
    vec![
        Caller::ApiKey {
            user_id: "user".into(),
            machine_id: "machine".into(),
            key_id: "key".into(),
        },
        Caller::BreakGlass,
        Caller::Browser {
            user_id: "user".into(),
        },
        Caller::BrowserConfined(Confinement {
            user_id: "user".into(),
            project_id: CALLER_PROJECT.into(),
            session_id: Some(AGENT_SESSION.into()),
            run_id: Some("run".into()),
            expires_at: i64::MAX,
        }),
        Caller::Agent(agent.clone()),
        Caller::Internal {
            family: "fixture",
            on_behalf: Some(Box::new(Caller::Agent(agent))),
        },
        Caller::DaemonOwned {
            pipeline_execution_id: Some("execution".into()),
            launcher: LauncherScope::bound(Some("user".into())),
        },
    ]
}

/// Whether the front door can admit `caller` on `/mcp`. The match names every class, so a
/// new class does not compile until it is placed here. An agent bearer reaches only the
/// routes the agent capability matrix holds; every other class is taken as admitted.
fn admitted_on_mcp(caller: &Caller) -> bool {
    match caller {
        Caller::Agent(_) => [Method::GET, Method::POST, Method::DELETE]
            .iter()
            .any(|method| capability_allows(method, "/mcp").is_some()),
        Caller::ApiKey { .. }
        | Caller::BreakGlass
        | Caller::Browser { .. }
        | Caller::BrowserConfined(_)
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => true,
        // Admitted only on the runtime handshake and the grant routes, never on /mcp.
        Caller::AgentRenewal(_) | Caller::RuntimeGrant(_) => false,
    }
}

/// `/mcp`'s call entry reads no tombstone before its pass because no caller class it
/// admits has a cancel namespace, so its admit registers every call unscoped. An agent
/// bearer has one, and the front door refuses it on `/mcp` before any call entry runs.
#[test]
fn no_caller_class_admitted_on_mcp_has_a_cancel_namespace() {
    let mut namespaced = 0;
    for caller in every_caller_class() {
        if Scope::of(Some(&Admission::Admitted(caller.clone()))).is_some() {
            namespaced += 1;
            assert!(
                !admitted_on_mcp(&caller),
                "a caller with a cancel namespace is admitted on /mcp: {caller:?}"
            );
        }
    }
    assert_eq!(namespaced, 1, "only an agent bearer has a cancel namespace");
}
