use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, Response, request::Parts};
use gobby_core::admission::{
    Admission, AgentClaims, Caller, Confinement, InternalCall, InternalCallError, OutboundRequest,
};
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{
    ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::KeyIdentity;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::{InternalCaller, VerifiedCredential};
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::{
    ExchangeClient, ExchangeDriver, Request as ExchangeRequest,
};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::authority::{DaemonOwnedAuthority, EffectAuthority};
use gobby_daemon::mcp::dispatch::CallContext;
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{POLICY_OP, WorkerHandle};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::serve_policy;
use gobby_daemon::mcp::session::{EffectBarrier, OwnerKey};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::periodic::PeriodicRequest;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::common::fixture_args::fixture_args;
use crate::mcp_intercept::{
    CALLER_PROJECT, CALLER_REF, CALLER_SESSION, FixedKey, Gap, Probe, SESSION, api_key_owner, auth,
    json_response, send, stub_backend,
};
use crate::mcp_mount::{CLASS_A_USER, class_a_database};
use crate::mcp_runtime::{ContextHandles, no_node_name};

const SERVER: &str = "fixture-policy-bind";
const TOOL: &str = "fixture_echo";
const KEY: &str = "fixture-policy-key";

#[derive(Default)]
struct Effects {
    dispatches: AtomicUsize,
    leases: Mutex<Vec<(String, String)>>,
    /// The principal each dispatch's handler was given.
    principals: Mutex<Vec<Option<String>>>,
    callers: Mutex<Vec<Option<ToolCaller>>>,
}

struct Family(Arc<Effects>);

fixture_args!(EchoArgs { "input" });

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let effects = Arc::clone(&self.0);
        ToolServer::new(
            SERVER,
            "Fixture server",
            vec![ToolDefinition::new(
                TOOL,
                "Fixture echo",
                move |context: ToolContext, EchoArgs(arguments)| {
                    effects.dispatches.fetch_add(1, Ordering::SeqCst);
                    effects
                        .principals
                        .lock()
                        .expect("principals")
                        .push(context.principal);
                    effects
                        .callers
                        .lock()
                        .expect("callers")
                        .push(context.caller);
                    async move { Ok(json!({"echo": arguments["input"]})) }
                },
            )],
        )
    }
}

impl LeaseStore for Effects {
    fn append<'a>(
        &'a self,
        session: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.leases
                .lock()
                .expect("lease writes")
                .push((session.into(), entry.into()));
            Ok(())
        })
    }
}

/// Resolves the fixture caller with the authority of the verified request, or, when
/// `as_caller` names one, of that caller as the front door would have verified it. As in
/// production, a request with no outbound form resolves with no authority.
struct Sessions {
    pool: Pool,
    as_caller: Option<Caller>,
}

/// The credential the front door verifies for `caller`, as admission attaches it.
fn credential(caller: &Caller) -> Option<VerifiedCredential> {
    match caller {
        Caller::ApiKey {
            user_id,
            machine_id,
            key_id,
        } => Some(VerifiedCredential::ApiKey(KeyIdentity {
            user_id: user_id.clone(),
            machine_id: machine_id.clone(),
            key_id: key_id.clone(),
        })),
        Caller::Browser { .. } => Some(VerifiedCredential::BrowserCookie("tok-a".into())),
        Caller::BrowserConfined(_) => {
            Some(VerifiedCredential::BrowserConfinedCookie("tok-b".into()))
        }
        Caller::Agent(claims) => {
            let mut bound = HeaderMap::new();
            bound.insert(
                "x-gobby-session-id",
                HeaderValue::from_str(&claims.session_id).expect("a session header"),
            );
            Some(VerifiedCredential::Bearer {
                authorization: HeaderValue::from_static(
                    "Bearer gobby-agent-v1.eyJraW5kIjoiYWdlbnQifQ.c2ln",
                ),
                bound,
            })
        }
        Caller::BreakGlass
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. }
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_) => None,
    }
}

/// The request parts of `caller` as the front door admitted and verified it.
fn verified_parts(caller: &Caller) -> Parts {
    let mut parts = Request::new(()).into_parts().0;
    parts.extensions.insert(Admission::Admitted(caller.clone()));
    if let Some(credential) = credential(caller) {
        parts.extensions.insert(credential);
    }
    parts
}

impl CallerSessions for Sessions {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            if reference != CALLER_REF || project.is_some_and(|project| project != CALLER_PROJECT) {
                return None;
            }
            let context = CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into()));
            // No request yields daemon-owned execution; its authority is built as the
            // daemon builds it.
            if let Some(owned) = self
                .as_caller
                .as_ref()
                .and_then(DaemonOwnedAuthority::from_caller)
            {
                return Some(context.with_authority(EffectAuthority::daemon_owned(owned)));
            }
            let substituted = self.as_caller.as_ref().map(verified_parts);
            let verified = substituted.as_ref().unwrap_or(inbound);
            Some(
                match EffectAuthority::from_verified(verified, &self.pool).await {
                    Ok(authority) => context.with_authority(authority),
                    Err(_) => context,
                },
            )
        })
    }
}

struct Internal;

impl InternalCall for Internal {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let bytes = to_bytes(outbound.body, 64 * 1024)
                .await
                .expect("internal request");
            let message: Value = serde_json::from_slice(&bytes).expect("internal RPC");
            let result = match message["method"].as_str() {
                Some("ping") => json!({}),
                Some("tools/call") => {
                    assert_eq!(message["params"]["name"], "list_tools");
                    json!({"structuredContent": {"success": true, "tools": []}})
                }
                method => panic!("unexpected internal method {method:?}"),
            };
            Ok(json_response(
                200,
                &json!({
                    "jsonrpc": "2.0", "id": message["id"], "result": result,
                }),
            ))
        })
    }
}

#[derive(Default)]
struct PolicyHolds {
    periodic_started: Notify,
    release_periodic: Notify,
    pass_started: Notify,
    release_pass: Notify,
}

#[derive(Clone)]
struct Worker {
    frames: Arc<Mutex<Vec<Value>>>,
    reply: Value,
    holds: Option<Arc<PolicyHolds>>,
}

impl WorkerChannel for Worker {
    async fn exchange(&mut self, bytes: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(bytes).expect("worker request envelope");
        self.frames
            .lock()
            .expect("worker frames")
            .push(frame["body"].clone());
        let result = if let Some(holds) = &self.holds {
            assert_eq!(
                frame["body"]["op"], "periodic.schedule",
                "policy must use HTTP"
            );
            holds.periodic_started.notify_one();
            holds.release_periodic.notified().await;
            json!({})
        } else {
            self.reply.clone()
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

fn exchange(worker: Worker, generation: u64) -> (ExchangeDriver, ExchangeClient<Worker>) {
    let (retire, _) = mpsc::unbounded_channel();
    ExchangeDriver::spawn(
        worker,
        WorkerSession::new(generation).expect("nonzero generation"),
        retire,
    )
}

async fn policy_backend(holds: Arc<PolicyHolds>) -> (InternalCaller, oneshot::Sender<()>) {
    const PATH: &str = "/api/internal/mcp-compat/tools/policy";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("policy listener");
    let target = listener.local_addr().expect("policy listener address");
    let router = axum::Router::new().route(
        PATH,
        axum::routing::post(move |headers: HeaderMap, body: Bytes| async move {
            assert_eq!(headers["x-gobby-internal-call"], "boot-secret");
            assert_eq!(headers["x-gobby-caller-class"], "daemon_owned");
            assert!(!headers.contains_key("authorization"));
            let wire: Value = serde_json::from_slice(&body).expect("policy request JSON");
            assert_eq!(wire["generation"], 7);
            assert!(wire["deadline_ms"].as_u64().is_some());
            let policy = &wire["request"];
            assert_eq!(policy["phase"], "before");
            assert!(
                policy.get("arguments").is_none(),
                "duplicate policy arguments"
            );
            let call = &policy["caller"];
            assert_eq!(call["server_name"], SERVER);
            assert_eq!(call["tool_name"], TOOL);
            let arguments = &call["arguments"];
            if arguments["input"] == "slow" {
                holds.pass_started.notify_one();
                holds.release_pass.notified().await;
            }
            let mut reply = allow();
            reply["arguments"] = arguments.clone();
            axum::Json(reply)
        }),
    );
    let (stop, stopped) = oneshot::channel();
    tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await
            .expect("serve policy");
    });
    let state = FrontDoorState::new(target, BackendState::Down, auth(Arc::new(FixedKey(KEY))));
    (InternalCaller::new(state), stop)
}

struct Fixture {
    door: FrontDoor,
    worker: Worker,
    publish: watch::Sender<Option<ExchangeClient<Worker>>>,
    gap: Arc<Gap>,
    effects: Arc<Effects>,
    _driver: ExchangeDriver,
    _status: watch::Sender<BackendStatus>,
    _policy_stop: Option<oneshot::Sender<()>>,
}

/// Who the fixture's MCP session is held for and how its callers are verified.
struct Door {
    /// The owner the MCP session entry is admitted for.
    owner: OwnerKey,
    /// The class A cookie verifier, when cookie callers are verified.
    cookies: Option<Arc<SessionCookieVerifier>>,
    /// The caller whose authority each resolved call carries in place of the request's.
    as_caller: Option<Caller>,
    /// The database caller authorities are read from.
    database_url: String,
    policy_holds: Option<Arc<PolicyHolds>>,
}

impl Default for Door {
    fn default() -> Self {
        Self {
            owner: api_key_owner(KEY),
            cookies: None,
            as_caller: None,
            database_url: "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test".into(),
            policy_holds: None,
        }
    }
}

impl Fixture {
    async fn new(mount: GatewayMount, reply: Value) -> Self {
        Self::with(mount, reply, Door::default()).await
    }

    async fn with(mount: GatewayMount, reply: Value, door: Door) -> Self {
        let effects = Arc::new(Effects::default());
        let registry = ToolRegistry::new(vec![Box::new(Family(Arc::clone(&effects)))])
            .expect("fixture tool registry");
        let worker = Worker {
            frames: Arc::default(),
            reply,
            holds: door.policy_holds.clone(),
        };
        let (driver, client) = exchange(worker.clone(), 7);
        let (publish, current) = watch::channel(Some(client));
        let entries = match mount {
            GatewayMount::Native => vec![(ToolKey::new(SERVER, TOOL), Backend::Native)],
            GatewayMount::Proxy => BackendTable::compiled_default(&registry)
                .entries()
                .map(|(key, backend)| (key.clone(), backend))
                .collect(),
        };
        let mut worker_handle = WorkerHandle::new(current);
        let policy_stop = if let Some(holds) = door.policy_holds {
            let (caller, stop) = policy_backend(holds).await;
            worker_handle = worker_handle.with_policy_http(caller);
            Some(stop)
        } else {
            None
        };
        let built = BackendTable::new(entries, serve_policy(worker_handle));
        assert!(
            built.is_ok(),
            "production policy must admit a Native entry: {:?}",
            built.as_ref().err()
        );
        let sessions = Sessions {
            pool: Pool::build(
                &door.database_url,
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-mcp-policy-bind-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("lazy pool for caller authority"),
            as_caller: door.as_caller,
        };
        let tools = NativeTools::new(registry, built.expect("bound table"), Arc::new(sessions))
            .with_leases(Arc::new(Leases::new(
                Arc::clone(&effects) as Arc<dyn LeaseStore>
            )));
        let gap = Arc::new(Gap::default());
        let mut extensions = Extensions::new();
        extensions.insert(Arc::new(Internal) as Arc<dyn InternalCall>);
        extensions.insert(Arc::clone(&gap) as Arc<dyn EffectBarrier>);
        extensions.insert(tools);
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let context = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
            .install(extensions, mount, no_node_name())
            .await;
        if mount == GatewayMount::Native {
            let runtime = context
                .extension::<NativeRuntime>()
                .expect("native runtime");
            let sessions = runtime.sessions().expect("MCP session table");
            sessions.admit(SESSION, door.owner, &sessions.snapshot());
        }
        let (backend, _) = stub_backend(Arc::new(Mutex::new(200))).await;
        let mut state = FrontDoorState {
            context: Arc::new(context),
            ..FrontDoorState::new(backend, BackendState::Down, auth(Arc::new(FixedKey(KEY))))
        };
        if let Some(cookies) = door.cookies {
            state = state.with_session_cookies(cookies);
        }
        let routes = RouteTable::new(&mount.families(FAMILIES), &BTreeMap::new(), &state);
        Self {
            door: FrontDoor::new(state, routes),
            worker,
            publish,
            gap,
            effects,
            _driver: driver,
            _status: status,
            _policy_stop: policy_stop,
        }
    }

    fn replace_during_fence(&self) -> ExchangeDriver {
        let (driver, replacement) = exchange(self.worker.clone(), 8);
        let publish = self.publish.clone();
        self.gap.arm(move || {
            publish.send_replace(Some(replacement));
        });
        driver
    }

    fn assert_effects(&self, frames: usize, dispatches: usize, leases: &[(String, String)]) {
        let messages = self.worker.frames.lock().expect("worker frames");
        assert_eq!(messages.len(), frames);
        for message in messages.iter() {
            assert_eq!(message["op"], POLICY_OP);
        }
        assert_eq!(self.effects.dispatches.load(Ordering::SeqCst), dispatches);
        assert_eq!(
            self.effects.leases.lock().expect("lease writes").as_slice(),
            leases
        );
    }

    fn principals(&self) -> Vec<Option<String>> {
        std::mem::take(&mut *self.effects.principals.lock().expect("principals"))
    }

    fn callers(&self) -> Vec<Option<ToolCaller>> {
        std::mem::take(&mut *self.effects.callers.lock().expect("callers"))
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        self.rpc_as(method, params, |probe| probe).await
    }

    async fn rpc_as(
        &self,
        method: &str,
        params: Value,
        credential: impl FnOnce(Probe) -> Probe,
    ) -> Value {
        self.rpc_with_id(json!(2), method, params, credential).await
    }

    async fn rpc_with_id(
        &self,
        id: Value,
        method: &str,
        params: Value,
        credential: impl FnOnce(Probe) -> Probe,
    ) -> Value {
        let probe = credential(Probe::post(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        })));
        let answered = send(&self.door, &probe).await;
        assert_eq!(answered.status, 200, "{answered:?}");
        let data = answered
            .body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("SSE data");
        let decoded: Value = serde_json::from_str(data).expect("JSON-RPC response");
        assert_eq!(decoded["id"], id);
        assert!(decoded["result"].is_object(), "{decoded}");
        decoded["result"].clone()
    }

    async fn call(&self, meta_tool: &str, arguments: Value) -> Value {
        self.rpc(
            "tools/call",
            json!({"name": meta_tool, "arguments": arguments}),
        )
        .await
    }

    async fn echo(&self) -> Value {
        self.echo_as(|probe| probe).await
    }

    async fn echo_as(&self, credential: impl FnOnce(Probe) -> Probe) -> Value {
        self.rpc_as(
            "tools/call",
            json!({"name": "call_tool", "arguments": {
                "server_name": SERVER, "tool_name": TOOL, "session_id": CALLER_REF,
                "arguments": {"input": "fixture"},
            }}),
            credential,
        )
        .await
    }
}

fn allow() -> Value {
    json!({
        "decision": "allow", "server_name": SERVER, "tool_name": TOOL,
        "arguments": {"input": "fixture"}, "effective_session_id": CALLER_SESSION,
        "project_id": CALLER_PROJECT, "dispatch_project_id": CALLER_PROJECT,
    })
}

fn lease() -> (String, String) {
    (CALLER_SESSION.into(), format!("{SERVER}:{TOOL}"))
}

#[tokio::test]
async fn independent_policy_passes_finish_while_a_pass_and_periodic_exchange_are_held() {
    let holds = Arc::new(PolicyHolds::default());
    let door = Door {
        database_url: std::env::var("DATABASE_URL").expect("isolated policy test database"),
        policy_holds: Some(Arc::clone(&holds)),
        ..Door::default()
    };
    let fixture = Arc::new(Fixture::with(GatewayMount::Native, allow(), door).await);
    let periodic = fixture
        .publish
        .borrow()
        .as_ref()
        .expect("current exchange")
        .try_request(ExchangeRequest::Periodic(PeriodicRequest::Schedule {
            generation: 7,
            bound_natives: Vec::new(),
        }))
        .expect("queued periodic exchange");

    let budget = Duration::from_secs(3);
    tokio::time::timeout(budget, holds.periodic_started.notified())
        .await
        .expect("periodic exchange started");
    let slow_fixture = Arc::clone(&fixture);
    let slow = tokio::spawn(async move { policy_echo(&slow_fixture, "slow").await });
    let fast_fixture = Arc::clone(&fixture);
    let mut fast = tokio::spawn(async move {
        let mut calls = JoinSet::new();
        for index in 0..8 {
            let fixture = Arc::clone(&fast_fixture);
            calls.spawn(async move {
                let input = format!("fast-{index}");
                policy_echo(&fixture, &input).await
            });
        }
        while let Some(call) = calls.join_next().await {
            call.expect("independent policy call");
        }
    });

    let observed = tokio::time::timeout(budget, async {
        holds.pass_started.notified().await;
        (&mut fast).await
    })
    .await;
    holds.release_pass.notify_one();
    holds.release_periodic.notify_one();
    periodic.await.expect("periodic exchange completed");
    slow.await.expect("slow policy call completed");
    if observed.is_err() {
        fast.await.expect("independent policy calls drained");
    }
    assert!(
        matches!(observed, Ok(Ok(()))),
        "independent calls must finish while the slow policy pass and periodic exchange are held: {observed:?}"
    );
}

async fn policy_echo(fixture: &Fixture, input: &str) {
    let result = fixture
        .rpc_with_id(
            json!(input),
            "tools/call",
            json!({
                "name": "call_tool", "arguments": {
                    "server_name": SERVER, "tool_name": TOOL, "session_id": CALLER_REF,
                    "arguments": {"input": input},
                },
            }),
            |probe| probe,
        )
        .await;
    assert_eq!(result["isError"], false, "{result}");
    let echo: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().expect("echo text"))
            .expect("echo object");
    assert_eq!(echo, json!({"echo": input}));
}

#[tokio::test]
async fn the_production_policy_serves_the_three_meta_tools_and_relays_other_mcp_requests() {
    let fixture = Fixture::new(GatewayMount::Native, allow()).await;
    let relayed = fixture.rpc("tools/list", json!({})).await;
    assert_eq!(relayed["content"][0]["text"], "relayed");
    let schema = fixture
        .call(
            "get_tool_schema",
            json!({
                "server_name": SERVER, "tool_name": TOOL, "session_id": CALLER_REF,
            }),
        )
        .await;
    assert_eq!(schema["structuredContent"]["tool"]["name"], TOOL);
    assert!(schema["structuredContent"]["tool"]["inputSchema"].is_object());
    let listed = fixture
        .call(
            "list_tools",
            json!({
                "server_name": SERVER, "session_id": CALLER_REF,
            }),
        )
        .await;
    assert_eq!(listed["structuredContent"]["tool_count"], 1);
    assert_eq!(listed["structuredContent"]["tools"][0]["name"], TOOL);
    fixture.assert_effects(0, 0, &[lease()]);
    let called = fixture.echo().await;
    assert_eq!(called["isError"], false);
    let result: Value =
        serde_json::from_str(called["content"][0]["text"].as_str().expect("echo text"))
            .expect("echo object");
    assert_eq!(result, json!({"echo": "fixture"}));
    fixture.assert_effects(1, 1, &[lease()]);
}

#[tokio::test]
async fn the_proxy_mount_relays_without_calling_the_worker() {
    let fixture = Fixture::new(GatewayMount::Proxy, allow()).await;
    let relayed = fixture.echo().await;
    assert_eq!(relayed["content"][0]["text"], "relayed");
    fixture.assert_effects(0, 0, &[]);
}

#[tokio::test]
async fn an_allow_replaced_at_the_fence_has_no_effect() {
    let fixture = Fixture::new(GatewayMount::Native, allow()).await;
    let _replacement = fixture.replace_during_fence();
    let answer = fixture.echo().await;
    assert_eq!(answer["isError"], true);
    assert_eq!(
        answer["content"][0]["text"],
        "Error: policy evaluation unavailable"
    );
    assert_eq!(
        fixture
            .publish
            .borrow()
            .as_ref()
            .expect("worker")
            .generation(),
        8
    );
    fixture.assert_effects(1, 0, &[]);
}

#[tokio::test]
async fn a_policy_invalid_answer_latches_only_while_its_worker_generation_is_published() {
    for decision in ["deny", "invalid"] {
        let reply = json!({"decision": decision, "payload": {
            "success": false, "error": "fixture invalid arguments", "error_code": "INVALID_ARGUMENTS",
            "schema": {"type": "object"},
        }});
        let current = Fixture::new(GatewayMount::Native, reply.clone()).await;
        let answer = current.echo().await;
        assert_eq!(answer["isError"], true);
        assert!(
            answer["content"][0]["text"]
                .as_str()
                .expect("error text")
                .contains("Correct schema:")
        );
        current.assert_effects(1, 0, &[lease()]);

        let stale = Fixture::new(GatewayMount::Native, reply).await;
        let _replacement = stale.replace_during_fence();
        assert_eq!(
            stale.echo().await,
            answer,
            "the invalid answer survives replacement"
        );
        assert_eq!(
            stale
                .publish
                .borrow()
                .as_ref()
                .expect("worker")
                .generation(),
            8
        );
        stale.assert_effects(1, 0, &[]);
    }
}

/// The two classes `/mcp` intercepts, an API key and a class A cookie, each through the real
/// front door, reach the Native handler as the operator: Python's request principal for
/// both is `None`, the operator (`src/gobby/servers/auth_service.py:578-595`). The class A
/// session lives in a run database on the test hub.
#[test]
fn a_native_handler_sees_the_operator_for_an_api_key_and_a_class_a_cookie() {
    // A fixed fixture value with no secret in it.
    let token = "class-a-principal-fixture-".repeat(3);
    let run = class_a_database(&token);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let by_key = Fixture::new(GatewayMount::Native, allow()).await;
        assert_eq!(by_key.echo().await["isError"], false);
        by_key.assert_effects(1, 1, &[]);
        assert_eq!(by_key.principals(), vec![Some("operator".to_owned())]);

        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mcp-policy-bind-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let door = Door {
            owner: OwnerKey::Browser {
                user_id: CLASS_A_USER.into(),
                cookie_session: token_hash(&token),
            },
            cookies: Some(Arc::new(SessionCookieVerifier::new(Arc::new(pool)))),
            as_caller: None,
            database_url: run.url().to_owned(),
            policy_holds: None,
        };
        let by_cookie = Fixture::with(GatewayMount::Native, allow(), door).await;
        let answer = by_cookie
            .echo_as(|probe| {
                probe
                    .without("authorization")
                    .set("cookie", &format!("gobby_session={token}"))
            })
            .await;
        assert_eq!(answer["isError"], false, "{answer}");
        by_cookie.assert_effects(1, 1, &[]);
        assert_eq!(by_cookie.principals(), vec![Some("operator".to_owned())]);
        assert_eq!(
            (by_key.callers(), by_cookie.callers()),
            (
                vec![Some(ToolCaller::ApiKey {
                    user_id: "user-1".into(),
                })],
                vec![Some(ToolCaller::Browser {
                    user_id: CLASS_A_USER.into(),
                })],
            ),
        );
    });
}

/// Every other authority keeps the principal it had. An agent bearer's call and daemon-owned
/// work each reach the Native handler with none. A confined browser session has no outbound
/// form, so it carries no authority, the allow authorizes nothing and no handler runs.
/// `/mcp` relays the agent and confined classes before any resolution, and no request
/// yields daemon-owned work, so each is substituted at the caller-session resolver.
#[tokio::test]
async fn every_other_authority_keeps_no_principal() {
    let agent = Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: CALLER_SESSION.into(),
        project_id: CALLER_PROJECT.into(),
        // Not a UUID, so no machine row is read.
        machine_id: "fixture-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    });
    let by_agent = Fixture::with(
        GatewayMount::Native,
        allow(),
        Door {
            as_caller: Some(agent),
            ..Door::default()
        },
    )
    .await;
    assert_eq!(by_agent.echo().await["isError"], false);
    by_agent.assert_effects(1, 1, &[]);
    assert_eq!(by_agent.principals(), vec![None]);

    // Daemon-owned work launched by an API key is still not the operator.
    let launcher = Caller::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: KEY.into(),
    };
    let owned = Caller::daemon_owned(Some(&launcher), None, Some("fixture-pipeline".into()));
    let by_owned = Fixture::with(
        GatewayMount::Native,
        allow(),
        Door {
            as_caller: Some(owned),
            ..Door::default()
        },
    )
    .await;
    assert_eq!(by_owned.echo().await["isError"], false);
    by_owned.assert_effects(1, 1, &[]);
    assert_eq!(by_owned.principals(), vec![None]);

    let confined = Caller::BrowserConfined(Confinement {
        user_id: CLASS_A_USER.into(),
        project_id: CALLER_PROJECT.into(),
        session_id: Some(CALLER_SESSION.into()),
        run_id: None,
        expires_at: 1_700_003_600,
    });
    let by_confined = Fixture::with(
        GatewayMount::Native,
        allow(),
        Door {
            as_caller: Some(confined),
            ..Door::default()
        },
    )
    .await;
    assert_eq!(by_confined.echo().await["isError"], true);
    by_confined.assert_effects(1, 0, &[]);
    assert_eq!(by_confined.principals(), Vec::<Option<String>>::new());
}

#[test]
fn a_native_agent_handler_sees_the_verified_machines_owner() {
    const OWNED: &str = "4d000000-0000-4000-8000-000000000001";
    const MISSING: &str = "4d000000-0000-4000-8000-000000000003";

    let run = class_a_database(&"agent-owner-fixture-".repeat(3));
    connect_readwrite_without_grant(run.url())
        .expect("connect the run database")
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES
             ($1::text::uuid, 'owned-fixture', $2::text::uuid)",
            &[&OWNED, &CLASS_A_USER],
        )
        .expect("seed the owned machine");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let mut callers = Vec::new();
        for machine_id in [OWNED, MISSING, "not-a-uuid"] {
            let caller = Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: CALLER_SESSION.into(),
                project_id: CALLER_PROJECT.into(),
                machine_id: machine_id.into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            });
            let fixture = Fixture::with(
                GatewayMount::Native,
                allow(),
                Door {
                    as_caller: Some(caller),
                    database_url: run.url().to_owned(),
                    ..Door::default()
                },
            )
            .await;
            let answer = fixture.echo().await;
            assert_eq!(answer["isError"], false, "{answer}");
            fixture.assert_effects(1, 1, &[]);
            callers.extend(fixture.callers());
        }
        assert_eq!(
            callers,
            [
                Some(ToolCaller::Session {
                    session_id: CALLER_SESSION.into(),
                    user_id: Some(CLASS_A_USER.into()),
                    project_id: CALLER_PROJECT.into(),
                }),
                Some(ToolCaller::Session {
                    session_id: CALLER_SESSION.into(),
                    user_id: None,
                    project_id: CALLER_PROJECT.into(),
                }),
                Some(ToolCaller::Session {
                    session_id: CALLER_SESSION.into(),
                    user_id: None,
                    project_id: CALLER_PROJECT.into(),
                }),
            ],
        );
    });
}
