//! Proxied `/mcp` calls through the compatibility endpoint, on the native mount, against a
//! scripted worker and a scripted endpoint.
//!
//! Every case drives a real front door on the native mount whose gateway is built from the
//! production constructors: the preflight as the Native policy, the resolving preflight as
//! the Proxy backend's policy, the endpoint client, and completion over the isolated test
//! hub. A Native fixture server is compiled Native; a Proxy fixture server has no entry, so
//! its tools are Proxy.
//!
//! - A Proxy call takes one resolving op first, then reaches the endpoint once with the
//!   decided tuple, the caller's own references, the decided pair and the op's ticket; the
//!   endpoint's pair is checked against the scope, and the after phase runs.
//! - A call outside the interception conditions relays whole.
//! - A session that dies, or a worker generation replaced, after the op sends nothing.
//! - A rewrite crosses backends: each decided target is dispatched once by its own backend,
//!   and a target neither backend serves answers the op's unresolved payload.
//! - A lost reply, an oversized reply, a reply naming another call and a reply in another
//!   pair each answer their own failure, with no after phase.
//! - A Native call is completed on `/mcp` as on REST: the after phase, then offload, with
//!   the handler given the scope's session and dispatch project.
//! - A cold native spawn preview of the production registry reaches Python nowhere (#27700).

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::admission::InternalCall;
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, Retire};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::authority::EffectAuthority;
use gobby_daemon::mcp::compat_client::{COMPAT_CALL_PATH, CompatClient};
use gobby_daemon::mcp::dispatch::{CallContext, PreDispatch};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{Preflight, WorkerHandle};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::session::EffectBarrier;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::mcp::{serve_completion, serve_proxy};
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, PipelineStore};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use crate::fixture_database::migrated_database;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, watch};

use crate::common::fixture_args::fixture_args;
use crate::mcp_intercept::{
    CALLER_PROJECT, CALLER_REF, CALLER_SESSION, FixedKey, Gap, Probe, Relayed, SESSION, Shared,
    api_key_owner, auth, send, stub_backend,
};
use crate::mcp_runtime::{ContextHandles, no_node_name};
use crate::mcp_spawn_preview;

#[path = "mcp_proxy_compat/pipeline_evaluation.rs"]
mod pipeline_evaluation;

/// The Native fixture server and the Proxy fixture server, which has no entry.
const NATIVE: &str = "fixture-proxy-native";
const REMOTE: &str = "fixture-proxy-remote";
const KEY: &str = "fixture-proxy-key";
/// The project the op answers as the dispatch project.
const DISPATCH_PROJECT: &str = "4b000000-0000-4000-8000-0000000000cc";
/// A session and a project no scope names.
const OTHER_SESSION: &str = "4b000000-0000-4000-8000-0000000000dd";
const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-0000000000ee";
/// Characters in a large Native result: over the default offload threshold.
const LARGE: usize = 20_000;
/// Bytes in an oversized Proxy result: over the after phase's request bound.
const OVERSIZED: usize = 17 * 1024 * 1024;
const TICKET: &str = "fixture-ticket";

/// What one Native handler was given: its session, its project and its arguments.
type Handed = (Option<String>, Option<String>, Value);

/// What every fixture part writes: one ordered log of op frames, endpoint sends and Native
/// dispatches, and what each received.
#[derive(Default)]
struct Log {
    events: Mutex<Vec<String>>,
    ops: Mutex<Vec<Value>>,
    sends: Mutex<Vec<Value>>,
    handed: Mutex<Vec<Handed>>,
    leases: AtomicUsize,
    lease_finished: Notify,
    /// Connections the scripted endpoint accepted, with or without a request.
    connections: AtomicUsize,
    /// How long the scripted worker takes to answer an after phase, in milliseconds.
    after_delay_ms: AtomicU64,
}

impl Log {
    fn note(&self, event: String) {
        self.events.lock().expect("the event log").push(event);
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().expect("the event log").clone()
    }

    fn ops(&self) -> Vec<Value> {
        self.ops.lock().expect("the op log").clone()
    }

    fn sends(&self) -> Vec<Value> {
        self.sends.lock().expect("the send log").clone()
    }

    fn handed(&self) -> Vec<Handed> {
        self.handed.lock().expect("the handed log").clone()
    }
}

// ---------------------------------------------------------------------------------------
// The scripted worker: each before phase answers the next scripted reply; every after phase
// answers that it ran.

struct Scripted {
    log: Arc<Log>,
    before: Arc<Mutex<VecDeque<Value>>>,
}

impl WorkerChannel for Scripted {
    async fn exchange(&mut self, bytes: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
        let request = frame["body"]["params"]["request"].clone();
        let phase = request["phase"].as_str().unwrap_or("").to_owned();
        self.log.note(format!("op {phase}"));
        self.log.ops.lock().expect("the op log").push(request);
        let result = if phase == "before" {
            self.before
                .lock()
                .expect("the script")
                .pop_front()
                .ok_or(ChannelError)?
        } else {
            let delay = self.log.after_delay_ms.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(delay)).await;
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

/// One worker generation's driver and client.
fn generation(
    log: &Arc<Log>,
    before: &Arc<Mutex<VecDeque<Value>>>,
    number: u64,
) -> (ExchangeDriver, ExchangeClient<Scripted>) {
    let (retire, _retired): (mpsc::UnboundedSender<Retire>, _) = mpsc::unbounded_channel();
    ExchangeDriver::spawn(
        Scripted {
            log: Arc::clone(log),
            before: Arc::clone(before),
        },
        WorkerSession::new(number).expect("a nonzero generation"),
        retire,
    )
}

// ---------------------------------------------------------------------------------------
// The scripted endpoint: it reads each request whole and answers by its next step.

/// What the endpoint does with one call.
enum Ep {
    /// Answers a dispatched reply echoing the request's decided call, in the decided
    /// session and the dispatch project, with this result, then applies the tweak.
    Echo(Value, fn(&mut Value)),
    /// Answers exactly this reply.
    Reply(Value),
    /// Answers this status with this body.
    Status(u16, Value),
    /// As [`Ep::Echo`] with this result and no tweak, once the test releases the reply.
    Held(Arc<ReplyGate>, Value),
    /// Reads the request and closes without answering.
    Lost,
}

#[derive(Default)]
struct ReplyGate {
    received: Notify,
    release: Notify,
    finished: Notify,
}

fn untouched(_: &mut Value) {}

fn echoed(request: &Value, result: Value) -> Value {
    json!({
        "compat": 1,
        "dispatched": true,
        "outcome_class": "executed",
        "server_name": request["server_name"],
        "tool_name": request["tool_name"],
        "arguments": request["arguments"],
        "effective_session_id": request["decided"]["session_id"],
        "project_id": DISPATCH_PROJECT,
        "result_type": "dict",
        "result": result,
    })
}

async fn endpoint(log: Arc<Log>, steps: Arc<Mutex<VecDeque<Ep>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the scripted endpoint");
    let addr = listener.local_addr().expect("the endpoint address");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            log.connections.fetch_add(1, Ordering::SeqCst);
            let (log, steps) = (Arc::clone(&log), Arc::clone(&steps));
            tokio::spawn(async move {
                let Some((target, body)) = read_request(&mut stream).await else {
                    return;
                };
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                log.note("endpoint".into());
                log.sends
                    .lock()
                    .expect("the send log")
                    .push(json!({"target": target, "body": request}));
                let step = steps.lock().expect("the endpoint script").pop_front();
                let mut gate = None;
                let (status, reply) = match step {
                    Some(Ep::Echo(result, tweak)) => {
                        let mut reply = echoed(&request, result);
                        tweak(&mut reply);
                        (200, reply)
                    }
                    Some(Ep::Reply(reply)) => (200, reply),
                    Some(Ep::Status(status, reply)) => (status, reply),
                    Some(Ep::Held(held, result)) => {
                        held.received.notify_one();
                        held.release.notified().await;
                        gate = Some(held);
                        (200, echoed(&request, result))
                    }
                    Some(Ep::Lost) | None => return,
                };
                let bytes = reply.to_string();
                let head = format!(
                    "HTTP/1.1 {status} Scripted\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(bytes.as_bytes()).await;
                let _ = stream.shutdown().await;
                if let Some(gate) = gate {
                    gate.finished.notify_one();
                }
            });
        }
    });
    addr
}

/// Reads one request: its target and the body its `content-length` names.
async fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    loop {
        let mut chunk = [0_u8; 8192];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if buffer.len() >= end + 4 + length {
            let target = head
                .lines()
                .next()
                .and_then(|line| line.split(' ').nth(1))
                .unwrap_or("")
                .to_owned();
            return Some((target, buffer[end + 4..end + 4 + length].to_vec()));
        }
    }
}

// ---------------------------------------------------------------------------------------
// The Native fixture tools.

struct Family(Arc<Log>);

impl Family {
    fn note(log: &Log, tool: &str, context: &ToolContext, arguments: &Value) {
        log.note(format!("native {tool}"));
        log.handed.lock().expect("the handed log").push((
            context.session_id.clone(),
            context.project_id.clone(),
            arguments.clone(),
        ));
    }
}

fixture_args!(RustOnlyArgs { "title" });

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        let (echo, large, rust_only) = (
            Arc::clone(&self.0),
            Arc::clone(&self.0),
            Arc::clone(&self.0),
        );
        ToolServer::new(
            NATIVE,
            "Native fixture server",
            vec![
                ToolDefinition::new(
                    "native_tool",
                    "Echoes its arguments",
                    move |context: ToolContext, arguments: Value| {
                        Family::note(&echo, "native_tool", &context, &arguments);
                        async move { Ok(json!({"success": true, "echo": arguments})) }
                    },
                ),
                ToolDefinition::new(
                    "large_tool",
                    "Answers a large success",
                    move |context: ToolContext, arguments: Value| {
                        Family::note(&large, "large_tool", &context, &arguments);
                        async move { Ok(json!({"success": true, "text": "x".repeat(LARGE)})) }
                    },
                ),
                ToolDefinition::new(
                    "rust_only_tool",
                    "A Native tool the Python registry lacks",
                    move |context: ToolContext, RustOnlyArgs(arguments)| {
                        Family::note(&rust_only, "rust_only_tool", &context, &arguments);
                        async move { Ok(json!({"success": true, "rust_only": arguments})) }
                    },
                ),
            ],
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
            self.0.lease_finished.notify_one();
            Ok(())
        })
    }
}

/// Resolves [`CALLER_REF`] to the fixture caller in its own project, whatever project the
/// call names, with the authority of its verified credential.
struct Sessions(Arc<Pool>);

impl CallerSessions for Sessions {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            if reference != CALLER_REF {
                return None;
            }
            let authority = EffectAuthority::from_verified(inbound, &self.0)
                .await
                .ok()?;
            Some(
                CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into()))
                    .with_authority(authority),
            )
        })
    }
}

// ---------------------------------------------------------------------------------------
// The run database.

struct Hub {
    pool: Arc<Pool>,
    runtime: tokio::runtime::Runtime,
    run: RunDatabase,
}

impl Hub {
    fn start() -> Self {
        let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("DATABASE_URL names the isolated test hub");
        let run = migrated_database(&guard).expect("start a migrated run database");
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{CALLER_PROJECT}', 'fixture-caller'), \
                 ('{DISPATCH_PROJECT}', 'fixture-dispatch');"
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
                    max_size: 2,
                    application_name: "gobby-gdaemon-mcp-proxy-compat-test".into(),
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

    /// Every stored result: its project, server and tool.
    fn stored(&self) -> Vec<(String, String, String)> {
        let mut client =
            connect_readwrite_without_grant(self.run.url()).expect("connect the run database");
        client
            .query(
                "SELECT project_id::text, server_name, tool_name FROM tool_results \
                 ORDER BY created_at",
                &[],
            )
            .expect("read the stored results")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    }

    /// Every stored result's content kind and content.
    fn stored_content(&self) -> Vec<(String, String)> {
        let mut client =
            connect_readwrite_without_grant(self.run.url()).expect("connect the run database");
        client
            .query(
                "SELECT content_kind, content FROM tool_results ORDER BY created_at",
                &[],
            )
            .expect("read the stored results")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }
}

// ---------------------------------------------------------------------------------------
// The gateway fixture.

struct Fixture {
    door: FrontDoor,
    log: Arc<Log>,
    before: Arc<Mutex<VecDeque<Value>>>,
    steps: Arc<Mutex<VecDeque<Ep>>>,
    publish: watch::Sender<Option<ExchangeClient<Scripted>>>,
    gap: Arc<Gap>,
    runtime: Arc<NativeRuntime>,
    /// What the backend standing in for Python was relayed.
    relayed: Shared<Vec<Relayed>>,
    _driver: ExchangeDriver,
    _status: watch::Sender<BackendStatus>,
}

impl Fixture {
    /// The native mount over the fixture tools, with the Proxy backend bound unless
    /// `proxy` is false.
    async fn new(hub: &Hub, proxy: bool) -> Self {
        Self::with(hub, proxy, None).await
    }

    /// As [`Fixture::new`], with the endpoint client sending to `unreachable` instead of the
    /// scripted endpoint when it is given.
    async fn with(hub: &Hub, proxy: bool, unreachable: Option<SocketAddr>) -> Self {
        let log = Arc::new(Log::default());
        let registry = ToolRegistry::new(vec![Box::new(Family(Arc::clone(&log)))])
            .expect("the fixture family composes");
        let entries = ["native_tool", "large_tool", "rust_only_tool"]
            .map(|tool| (ToolKey::new(NATIVE, tool), Backend::Native));
        Self::over(
            hub,
            registry,
            entries.into(),
            log,
            proxy,
            unreachable,
            false,
        )
        .await
    }

    /// As [`Fixture::with`], over `registry` routed by `entries`.
    async fn over(
        hub: &Hub,
        registry: ToolRegistry,
        entries: Vec<(ToolKey, Backend)>,
        log: Arc<Log>,
        proxy: bool,
        unreachable: Option<SocketAddr>,
        observe_python_connections: bool,
    ) -> Self {
        let before = Arc::new(Mutex::new(VecDeque::new()));
        let steps = Arc::new(Mutex::new(VecDeque::new()));
        let (driver, client) = generation(&log, &before, 7);
        let (publish, current) = watch::channel(Some(client));
        let policy = Arc::new(Preflight::new(WorkerHandle::new(current.clone())));
        let table = BackendTable::new(entries, Some(policy as Arc<dyn PreDispatch>))
            .expect("Native entries build with the preflight bound");
        let scripted = endpoint(Arc::clone(&log), Arc::clone(&steps)).await;
        let address = unreachable.unwrap_or(scripted);
        let secret = AuthState::new("compat-boot-secret".into(), None, Default::default())
            .expect("the endpoint client's auth");
        let client = CompatClient::new(
            InternalCaller::new(FrontDoorState::new(
                address,
                BackendState::Down,
                Arc::new(secret),
            )),
            64 * 1024 * 1024,
            2,
        );
        let mut tools =
            NativeTools::new(registry, table, Arc::new(Sessions(Arc::clone(&hub.pool))))
                .with_leases(Arc::new(Leases::new(Arc::new(CountingLeases(Arc::clone(
                    &log,
                ))))))
                .with_post_dispatch(serve_completion(
                    WorkerHandle::new(current.clone()),
                    Arc::clone(&hub.pool),
                ));
        if proxy {
            tools = tools.with_proxy(serve_proxy(WorkerHandle::new(current), client));
        }
        let gap = Arc::new(Gap::default());
        let mut extensions = Extensions::new();
        extensions.insert(Arc::new(NoInternal) as Arc<dyn InternalCall>);
        extensions.insert(Arc::clone(&gap) as Arc<dyn EffectBarrier>);
        extensions.insert(tools);
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let context = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
            .install(extensions, GatewayMount::Native, no_node_name())
            .await;
        let runtime = context
            .extension::<NativeRuntime>()
            .expect("the native runtime");
        let sessions = runtime.sessions().expect("the MCP session table");
        sessions.admit(SESSION, api_key_owner(KEY), &sessions.snapshot());
        let (backend, relayed) = if observe_python_connections {
            (scripted, Default::default())
        } else {
            stub_backend(Arc::new(Mutex::new(200))).await
        };
        let state = FrontDoorState {
            context: Arc::new(context),
            ..FrontDoorState::new(backend, BackendState::Down, auth(Arc::new(FixedKey(KEY))))
        };
        let routes = RouteTable::new(
            &GatewayMount::Native.families(FAMILIES),
            &BTreeMap::new(),
            &state,
        );
        Self {
            door: FrontDoor::new(state, routes),
            log,
            before,
            steps,
            publish,
            gap,
            runtime,
            relayed,
            _driver: driver,
            _status: status,
        }
    }

    fn decide(&self, reply: Value) {
        self.before.lock().expect("the script").push_back(reply);
    }

    fn endpoint(&self, step: Ep) {
        self.steps
            .lock()
            .expect("the endpoint script")
            .push_back(step);
    }

    /// Publishes another worker generation in the gap between the op and the effect.
    fn replace_in_gap(&self) -> ExchangeDriver {
        let (driver, replacement) = generation(&self.log, &self.before, 8);
        let publish = self.publish.clone();
        self.gap.arm(move || {
            publish.send_replace(Some(replacement));
        });
        driver
    }

    /// Ends the `/mcp` session in the gap between the op and the effect.
    fn end_session_in_gap(&self) {
        let runtime = Arc::clone(&self.runtime);
        self.gap.arm(move || {
            if let Some(sessions) = runtime.sessions() {
                sessions.begin_delete(SESSION, &api_key_owner(KEY));
            }
        });
    }

    /// Calls `server:tool` with `arguments` through `call_tool`, naming `project` when
    /// given, and answers the HTTP status and the call's result object.
    async fn call(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        project: Option<&str>,
    ) -> (u16, Value) {
        let mut wrapper = json!({
            "server_name": server, "tool_name": tool, "session_id": CALLER_REF,
            "arguments": arguments,
        });
        if let Some(project) = project {
            wrapper["project_id"] = json!(project);
        }
        let answered = send(
            &self.door,
            &Probe::post(&json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": {"name": "call_tool", "arguments": wrapper},
            })),
        )
        .await;
        let result = answered
            .body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
            .map_or(Value::Null, |message| message["result"].clone());
        (answered.status, result)
    }

    fn sends(&self) -> Vec<Value> {
        self.log.sends()
    }

    fn phases(&self) -> Vec<String> {
        self.log
            .ops()
            .iter()
            .map(|op| op["phase"].as_str().unwrap_or("").to_owned())
            .collect()
    }
}

/// The internal caller the session table probes with: every ping answers.
struct NoInternal;

impl InternalCall for NoInternal {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: gobby_core::admission::OutboundRequest,
    ) -> BoxFut<
        'a,
        Result<axum::http::Response<axum::body::Body>, gobby_core::admission::InternalCallError>,
    > {
        Box::pin(async move {
            let bytes = axum::body::to_bytes(outbound.body, 64 * 1024)
                .await
                .unwrap_or_default();
            let message: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            Ok(crate::mcp_intercept::json_response(
                200,
                &json!({"jsonrpc": "2.0", "id": message["id"], "result": {}}),
            ))
        })
    }
}

// ---------------------------------------------------------------------------------------
// Replies and readings.

/// An allow deciding `server:tool` with `arguments`, with `extra` keys merged in.
fn allow(server: &str, tool: &str, arguments: Value, extra: Value) -> Value {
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
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            reply[key] = value;
        }
    }
    reply
}

fn ticketed(server: &str, tool: &str, arguments: Value) -> Value {
    allow(server, tool, arguments, json!({"ticket": TICKET}))
}

/// The text of a call result's first content block.
fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The JSON a successful result's text carries.
fn parsed(result: &Value) -> Value {
    serde_json::from_str(&text(result)).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------------------
// Cases.

/// A Proxy call takes one resolving op first, then reaches the endpoint once with the
/// decided tuple, the caller's own references, the decided pair and the op's ticket. The
/// endpoint's pair is the scope's, so the result answers and the after phase runs with the
/// caller and the dispatched identities.
#[test]
fn a_proxy_call_reaches_the_endpoint_once_after_one_resolving_op_with_its_ticket() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({"q": 1})));
        fixture.endpoint(Ep::Echo(json!({"success": true, "answer": 42}), untouched));
        let (status, result) = fixture
            .call(REMOTE, "remote_tool", json!({"q": 1}), Some(OTHER_PROJECT))
            .await;
        assert_eq!(status, 200);
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(parsed(&result), json!({"answer": 42}));
        assert_eq!(fixture.log.events(), ["op before", "endpoint", "op after"]);
        let ops = fixture.log.ops();
        assert_eq!(
            (
                ops[0]["resolve"].clone(),
                ops[0]["server_name"].clone(),
                ops[0]["session_id"].clone(),
            ),
            (json!(true), json!(REMOTE), json!(CALLER_SESSION))
        );
        assert_eq!(
            fixture.sends(),
            [json!({"target": COMPAT_CALL_PATH, "body": {
                "surface": "mcp",
                "server_name": REMOTE,
                "tool_name": "remote_tool",
                "arguments": {"q": 1},
                "session_id": CALLER_REF,
                "project_id": OTHER_PROJECT,
                "decided": {"session_id": CALLER_SESSION, "project_id": CALLER_PROJECT},
                "prepared": {"ticket": TICKET},
                "cli_internal": false,
            }})]
        );
        assert_eq!(
            (
                ops[1]["final"].clone(),
                ops[1]["effective_session_id"].clone(),
                ops[1]["dispatch_project_id"].clone(),
            ),
            (
                json!({"server_name": REMOTE, "tool_name": "remote_tool", "arguments": {"q": 1}}),
                json!(CALLER_SESSION),
                json!(DISPATCH_PROJECT),
            )
        );
    });
}

/// A call whose caller session does not resolve still relays whole, as does a Proxy call
/// on a gateway with no Proxy backend bound: no op runs and nothing reaches the endpoint.
#[test]
fn a_call_outside_the_interception_conditions_relays_whole() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let bound = Fixture::new(&hub, true).await;
        let answered = send(
            &bound.door,
            &Probe::post(&json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {"name": "call_tool", "arguments": {
                    "server_name": REMOTE, "tool_name": "remote_tool", "session_id": "#404",
                }},
            })),
        )
        .await;
        assert!(answered.body.contains("relayed"), "{answered:?}");
        let unbound = Fixture::new(&hub, false).await;
        unbound.decide(ticketed(REMOTE, "remote_tool", json!({})));
        let (_, relayed) = unbound.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(text(&relayed), "relayed");
        assert_eq!(
            (bound.log.events(), unbound.log.events()),
            (Vec::<String>::new(), Vec::<String>::new())
        );
    });
}

/// After the op, a session that died answers the SDK's 404 and a replaced worker
/// generation answers "policy evaluation unavailable", on the Proxy leg and on the Native
/// leg; none runs a handler, sends anything to the endpoint or runs an after phase.
#[test]
fn a_dead_session_or_a_replaced_generation_after_the_op_sends_nothing() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let dead = Fixture::new(&hub, true).await;
        dead.decide(ticketed(REMOTE, "remote_tool", json!({})));
        dead.end_session_in_gap();
        let (status, _) = dead.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(status, 404);
        assert_eq!(dead.log.events(), ["op before"]);

        let stale = Fixture::new(&hub, true).await;
        stale.decide(ticketed(REMOTE, "remote_tool", json!({})));
        let _replacement = stale.replace_in_gap();
        let (status, result) = stale.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(
            (status, text(&result)),
            (200, "Error: policy evaluation unavailable".to_owned())
        );
        assert_eq!(stale.log.events(), ["op before"]);

        let native = Fixture::new(&hub, true).await;
        native.decide(allow(NATIVE, "rust_only_tool", json!({}), json!({})));
        let _replacement = native.replace_in_gap();
        let (status, result) = native.call(NATIVE, "rust_only_tool", json!({}), None).await;
        assert_eq!(
            (status, text(&result)),
            (200, "Error: policy evaluation unavailable".to_owned())
        );
        assert_eq!(native.log.events(), ["op before"]);
    });
}

/// A rewrite crosses backends. A Proxy call rewritten to a Native tool the Python registry
/// lacks (so the op answers it unresolved) dispatches natively once with the decided
/// arguments; a Native call rewritten to a Proxy tool reaches the endpoint once with its
/// ticket and exactly the decided arguments; a Proxy call rewritten to a name neither
/// backend serves answers the unresolved payload and sends nothing.
#[test]
fn a_rewrite_dispatches_the_decided_target_once_through_its_own_backend() {
    let unresolved = |server: &str| {
        json!({
            "success": false,
            "error": format!("Unknown server '{server}'"),
            "error_code": "SERVER_NOT_FOUND",
        })
    };
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let to_native = Fixture::new(&hub, true).await;
        to_native.decide(allow(
            NATIVE,
            "rust_only_tool",
            json!({"title": "decided"}),
            json!({"unresolved": unresolved(NATIVE)}),
        ));
        let (_, result) = to_native
            .call(REMOTE, "remote_tool", json!({"title": "as called"}), None)
            .await;
        assert_eq!(parsed(&result), json!({"rust_only": {"title": "decided"}}));
        assert_eq!(
            to_native.log.events(),
            ["op before", "native rust_only_tool", "op after"]
        );
        let handed = to_native.log.handed();
        assert_eq!(handed[0].2, json!({"title": "decided"}));

        let to_proxy = Fixture::new(&hub, true).await;
        to_proxy.decide(ticketed(
            REMOTE,
            "create_fixture",
            json!({"title": "decided"}),
        ));
        to_proxy.endpoint(Ep::Echo(
            json!({"success": true, "created": true}),
            untouched,
        ));
        let (_, result) = to_proxy
            .call(NATIVE, "native_tool", json!({"title": "as called"}), None)
            .await;
        assert_eq!(parsed(&result), json!({"created": true}));
        assert_eq!(to_proxy.log.events(), ["op before", "endpoint", "op after"]);
        let sent = &to_proxy.sends()[0]["body"];
        assert_eq!(
            sent,
            &json!({
                "surface": "mcp",
                "server_name": REMOTE,
                "tool_name": "create_fixture",
                "arguments": {"title": "decided"},
                "session_id": CALLER_REF,
                "decided": {"session_id": CALLER_SESSION, "project_id": CALLER_PROJECT},
                "prepared": {"ticket": TICKET},
                "cli_internal": false,
            }),
            "the endpoint got exactly the decided call"
        );
        assert_eq!(
            sent["arguments"], handed[0].2,
            "both arms carry the same decided arguments, with no added project"
        );

        let nowhere = Fixture::new(&hub, true).await;
        nowhere.decide(allow(
            "fixture-nowhere",
            "missing_tool",
            json!({}),
            json!({"unresolved": unresolved("fixture-nowhere")}),
        ));
        let (_, result) = nowhere.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(
            (result["isError"].clone(), text(&result)),
            (
                json!(true),
                "Error: Unknown server 'fixture-nowhere'".to_owned()
            )
        );
        assert_eq!(nowhere.log.events(), ["op before"]);
        assert!(nowhere.sends().is_empty());
    });
}

/// A resolving allow that carries neither a ticket nor an unresolved payload is refused,
/// and nothing reaches the endpoint.
#[test]
fn a_proxy_allow_without_a_ticket_is_refused_and_sends_nothing() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(allow(REMOTE, "remote_tool", json!({}), json!({})));
        let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(text(&result), "Error: policy evaluation refused");
        assert_eq!(fixture.log.events(), ["op before"]);
    });
}

/// A reply lost after the call was written answers that the call may have run, and runs
/// no after phase; the call is sent once.
#[test]
fn a_lost_reply_answers_that_the_call_may_have_run_with_no_after_phase() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        fixture.endpoint(Ep::Lost);
        let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(
            text(&result),
            "Error: the call may have run; its reply was lost"
        );
        assert_eq!(fixture.log.events(), ["op before", "endpoint"]);
    });
    assert!(hub.stored().is_empty());
}

/// The endpoint can fail unexpectedly after it dispatched, so its 5xx answers that the call
/// may have run. A 4xx comes before any dispatch and answers the refusal.
#[test]
fn an_endpoint_failure_answers_that_the_call_may_have_run() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        for (status, answer) in [
            (500, "Error: the call may have run; its reply was lost"),
            (502, "Error: the call may have run; its reply was lost"),
            (409, "Error: the compatibility endpoint refused the call"),
        ] {
            let fixture = Fixture::new(&hub, true).await;
            fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
            fixture.endpoint(Ep::Status(status, json!({"error": "fixture"})));
            let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
            assert_eq!(text(&result), answer, "{status}");
            assert_eq!(fixture.log.events(), ["op before", "endpoint"], "{status}");
        }
    });
}

/// After the stop closes admission, Python's admission gate refuses the endpoint 503
/// `shutdown_in_progress` before any route runs, so the call never ran: it answers the
/// refusal. Only that exact status and code is the gate's; any other 5xx may have run.
#[test]
fn the_admission_gates_refusal_answers_the_refusal_and_never_that_the_call_may_have_run() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let gate = json!({"error": "Daemon is shutting down", "code": "shutdown_in_progress"});
        for (status, body, answer) in [
            (
                503,
                gate.clone(),
                "Error: the compatibility endpoint refused the call",
            ),
            (
                503,
                json!({"error": "Service Unavailable"}),
                "Error: the call may have run; its reply was lost",
            ),
            (
                500,
                gate,
                "Error: the call may have run; its reply was lost",
            ),
        ] {
            let fixture = Fixture::new(&hub, true).await;
            fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
            fixture.endpoint(Ep::Status(status, body.clone()));
            let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
            assert_eq!(text(&result), answer, "{status} {body}");
            assert_eq!(fixture.log.events(), ["op before", "endpoint"], "{status}");
        }
    });
    assert!(hub.stored().is_empty());
}

/// The first wait tool the wrapper contract names: a call the wrapper guards with a limit.
fn wait_tool() -> String {
    let contract: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../gmcp/contracts/mcp_wrapper.v1.json"
    )))
    .expect("the wrapper contract");
    contract["wait_tool_names"][0]
        .as_str()
        .expect("a wait tool name")
        .to_owned()
}

/// The wrapper's limit bounds only the wait for the endpoint. A guarded call whose endpoint
/// answers within the limit completes in full even when its after phase outlasts it: the
/// caller gets the result, never a timeout while an after frame it started still runs. An
/// endpoint that answers after the limit is answered as a timeout (the wrapper's, or the
/// compat client's own deadline at the same instant), and no after frame follows it.
#[test]
fn the_wrapper_limit_bounds_the_endpoint_wait_and_never_cuts_off_completion() {
    // The limit is the 0.1 s timeout plus the wrapper's 5 s grace.
    let past_the_limit = Duration::from_secs(7);
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let wait = wait_tool();
        let arguments = json!({"timeout": 0.1});

        let completes = Fixture::new(&hub, true).await;
        completes.decide(ticketed(REMOTE, &wait, arguments.clone()));
        completes.endpoint(Ep::Echo(json!({"success": true, "done": true}), untouched));
        let delay = u64::try_from(past_the_limit.as_millis()).expect("a short delay");
        completes.log.after_delay_ms.store(delay, Ordering::SeqCst);
        let (_, result) = completes.call(REMOTE, &wait, arguments.clone(), None).await;
        assert_eq!(parsed(&result), json!({"done": true}), "{result}");
        assert_eq!(
            completes.log.events(),
            ["op before", "endpoint", "op after"]
        );

        let times_out = Fixture::new(&hub, true).await;
        times_out.decide(ticketed(REMOTE, &wait, arguments.clone()));
        let gate = Arc::new(ReplyGate::default());
        times_out.endpoint(Ep::Held(Arc::clone(&gate), json!({"success": true})));
        let (_, result) = times_out.call(REMOTE, &wait, arguments, None).await;
        let timed_out = parsed(&result)["mcp_wrapper_timeout"] == true
            || text(&result) == "Error: the call may have run; its reply was lost";
        assert!(timed_out, "{result}");
        // The endpoint's late reply arrives with nobody waiting; nothing completes it.
        gate.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), gate.finished.notified())
            .await
            .expect("the endpoint attempted its late reply");
        assert_eq!(times_out.log.events(), ["op before", "endpoint"]);
    });
}

/// A Proxy call whose connection drops while the endpoint runs it still finishes, with or
/// without the wrapper's limit: the after phase runs once, and the schema lease the
/// endpoint's argument error unlocks is written.
#[test]
fn a_proxy_call_outlives_its_dropped_connection() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let mut observed = Vec::new();
        let rows = [
            ("remote_tool".to_owned(), json!({})),
            (wait_tool(), json!({"timeout": 120})),
        ];
        for (tool, arguments) in rows {
            let fixture = Fixture::new(&hub, true).await;
            fixture.decide(ticketed(REMOTE, &tool, arguments.clone()));
            let refusal = json!({
                "success": false, "error": "fixture refusal", "error_code": "INVALID_ARGUMENTS",
                "schema": {"type": "object"},
            });
            let gate = Arc::new(ReplyGate::default());
            fixture.endpoint(Ep::Held(Arc::clone(&gate), refusal));
            tokio::select! {
                answer = fixture.call(REMOTE, &tool, arguments, None) => {
                    panic!("the call answered before its connection dropped: {answer:?}")
                }
                received = tokio::time::timeout(Duration::from_secs(5), gate.received.notified()) => {
                    received.expect("the request reached the endpoint");
                }
            }
            gate.release.notify_one();
            let leased =
                tokio::time::timeout(Duration::from_secs(5), fixture.log.lease_finished.notified())
                    .await;
            observed.push((leased.is_ok(), fixture.log.events()));
        }
        let finished = (
            true,
            ["op before", "endpoint", "op after"]
                .map(str::to_owned)
                .to_vec(),
        );
        assert_eq!(observed, [finished.clone(), finished]);
    });
}

fn as_tool_result(reply: &mut Value) {
    reply["result_type"] = json!("call_tool_result");
}

/// An endpoint reply carrying an MCP tool result completes as one: the after phase gets it
/// as a `call_tool_result`, so Python rehydrates the model, and a large text block is stored
/// as its text, not as the JSON of the result around it.
#[test]
fn an_endpoint_tool_result_reaches_the_after_phase_and_offload_as_a_tool_result() {
    let hub = Hub::start();
    let block = "y".repeat(LARGE);
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        fixture.endpoint(Ep::Echo(
            json!({"content": [{"type": "text", "text": block}], "isError": false}),
            as_tool_result,
        ));
        let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
        let envelope = parsed(&result);
        assert_eq!(
            (&envelope["offloaded"], &envelope["content_kind"]),
            (&json!(true), &json!("text")),
            "{}",
            text(&result).chars().take(400).collect::<String>()
        );
        let ops = fixture.log.ops();
        assert_eq!(fixture.phases(), ["before", "after"]);
        assert_eq!(ops[1]["result_type"], "call_tool_result");
        assert_eq!(ops[1]["result"]["content"][0]["type"], "text");
    });
    assert!(
        hub.stored_content() == [("text".to_owned(), block)],
        "the block was stored as its text"
    );
}

/// An endpoint tool result carrying an image stays inline whatever its size, as Python keeps
/// a non-text result: nothing is stored and the result answers as it stands.
#[test]
fn an_endpoint_tool_result_with_an_image_stays_inline() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        let image = json!({"type": "image", "data": "A".repeat(LARGE), "mimeType": "image/png"});
        fixture.endpoint(Ep::Echo(
            json!({"content": [image.clone()], "isError": false}),
            as_tool_result,
        ));
        let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
        assert!(
            result["content"] == json!([image]),
            "the image answered inline: {}",
            result.to_string().chars().take(400).collect::<String>()
        );
        assert_eq!(fixture.phases(), ["before", "after"]);
    });
    assert!(hub.stored_content().is_empty());
}

/// A 17 MiB result runs once, is too large for the after phase, which is skipped, and
/// answers offload's too-large envelope: nothing is stored and nothing is tracked.
#[test]
fn an_oversized_result_runs_once_skips_the_after_phase_and_answers_the_too_large_envelope() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        fixture.endpoint(Ep::Echo(
            json!({"success": true, "text": "y".repeat(OVERSIZED)}),
            untouched,
        ));
        let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
        let envelope = parsed(&result);
        let mut keys: Vec<&str> = envelope
            .as_object()
            .map(|object| object.keys().map(String::as_str).collect())
            .unwrap_or_default();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "content_kind",
                "guidance",
                "offloaded",
                "reason",
                "retrieval_available",
                "server_name",
                "stored",
                "stored_chars",
                "tool_name",
                "total_chars",
            ],
            "{}",
            text(&result).chars().take(400).collect::<String>()
        );
        assert_eq!(
            [
                &envelope["reason"],
                &envelope["offloaded"],
                &envelope["stored"],
                &envelope["stored_chars"],
                &envelope["retrieval_available"],
                &envelope["server_name"],
                &envelope["tool_name"],
            ],
            [
                &json!("too_large"),
                &json!(false),
                &json!(false),
                &json!(0),
                &json!(false),
                &json!(REMOTE),
                &json!("remote_tool"),
            ]
        );
        // One handler run and no after phase, so the tracker wrote nothing.
        assert_eq!(fixture.log.events(), ["op before", "endpoint"]);
    });
    assert!(hub.stored().is_empty());
}

/// The endpoint's own too-large reply answers that the call ran and its result exceeded
/// the bound, with no after phase.
#[test]
fn an_endpoint_too_large_reply_answers_that_the_call_ran() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        fixture.endpoint(Ep::Reply(json!({
            "compat": 1, "dispatched": true, "outcome_class": "executed",
            "result_type": "too_large", "result_bytes": 600_000_000_u64,
        })));
        let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(
            text(&result),
            "Error: the call ran; its result exceeded the reply bound"
        );
        assert_eq!(fixture.log.events(), ["op before", "endpoint"]);
    });
}

/// A dispatched reply naming another server or tool, or changing or dropping a decided
/// argument, answers "dispatch identity mismatch" with the one handler effect the endpoint
/// reports and no after phase; arguments the endpoint injects are accepted, and the after
/// phase gets them in the call as it ran.
#[test]
fn a_reply_naming_another_call_answers_dispatch_identity_mismatch() {
    fn other_server(reply: &mut Value) {
        reply["server_name"] = json!("fixture-proxy-other");
    }
    fn other_tool(reply: &mut Value) {
        reply["tool_name"] = json!("other_tool");
    }
    fn changed_argument(reply: &mut Value) {
        reply["arguments"]["q"] = json!(2);
    }
    fn injected(reply: &mut Value) {
        reply["arguments"]["session_id"] = json!(CALLER_SESSION);
        reply["arguments"]["project_id"] = json!(DISPATCH_PROJECT);
    }
    let hub = Hub::start();
    hub.runtime.block_on(async {
        for (tweak, mismatched) in [
            (other_server as fn(&mut Value), true),
            (other_tool, true),
            (changed_argument, true),
            (injected, false),
        ] {
            let fixture = Fixture::new(&hub, true).await;
            fixture.decide(ticketed(REMOTE, "remote_tool", json!({"q": 1})));
            fixture.endpoint(Ep::Echo(json!({"success": true}), tweak));
            let (_, result) = fixture
                .call(REMOTE, "remote_tool", json!({"q": 1}), None)
                .await;
            if mismatched {
                assert_eq!(
                    text(&result),
                    "Error: the call ran; dispatch identity mismatch"
                );
                assert_eq!(fixture.log.events(), ["op before", "endpoint"]);
            } else {
                assert_eq!(result["isError"], false, "{result}");
                assert_eq!(fixture.log.events(), ["op before", "endpoint", "op after"]);
                assert_eq!(
                    fixture.log.ops()[1]["final"]["arguments"],
                    json!({"q": 1, "session_id": CALLER_SESSION, "project_id": DISPATCH_PROJECT})
                );
            }
        }
    });
}

/// Python fills `parent_session_id` in with the effective session for the two agent spawn
/// tools when the decided value is absent or falsy. That one change is accepted, and the
/// after phase gets it. A replaced truthy value, another value than the effective session, a
/// reply with no effective session, and any other server or tool answer the mismatch.
#[test]
fn only_pythons_parent_session_injection_is_accepted() {
    type Tweak = fn(&mut Value);
    const AGENTS: &str = "gobby-agents";
    const SPAWN: &str = "spawn_agent";
    fn parent(reply: &mut Value) {
        reply["arguments"]["parent_session_id"] = json!(CALLER_SESSION);
    }
    fn other_parent(reply: &mut Value) {
        reply["arguments"]["parent_session_id"] = json!(OTHER_SESSION);
    }
    fn no_session(reply: &mut Value) {
        reply["arguments"]["parent_session_id"] = Value::Null;
        reply["effective_session_id"] = Value::Null;
    }
    fn empty_session(reply: &mut Value) {
        reply["arguments"]["parent_session_id"] = json!("");
        reply["effective_session_id"] = json!("");
    }
    let absent = || json!({"q": 1});
    let given = |value: Value| json!({"q": 1, "parent_session_id": value});
    let mut cases: Vec<(&str, &str, Value, Tweak, bool)> = vec![
        (AGENTS, SPAWN, absent(), parent, true),
        (AGENTS, "evaluate_spawn", absent(), parent, true),
    ];
    for falsy in [
        Value::Null,
        json!(false),
        json!(0),
        json!(0.0),
        json!(""),
        json!([]),
        json!({}),
    ] {
        cases.push((AGENTS, SPAWN, given(falsy), parent, true));
    }
    for truthy in [
        json!(OTHER_SESSION),
        json!(true),
        json!(1),
        json!([0]),
        json!("0"),
    ] {
        cases.push((AGENTS, SPAWN, given(truthy), parent, false));
    }
    cases.extend([
        (AGENTS, SPAWN, absent(), other_parent as Tweak, false),
        (AGENTS, SPAWN, absent(), no_session, false),
        (AGENTS, SPAWN, absent(), empty_session, false),
        (AGENTS, "other_tool", absent(), parent, false),
        (REMOTE, SPAWN, absent(), parent, false),
    ]);
    let hub = Hub::start();
    hub.runtime.block_on(async {
        for (server, tool, decided, tweak, accepted) in cases {
            let fixture = Fixture::new(&hub, true).await;
            fixture.decide(ticketed(server, tool, decided.clone()));
            fixture.endpoint(Ep::Echo(json!({"success": true}), tweak));
            let (_, result) = fixture.call(server, tool, decided.clone(), None).await;
            let case = format!("{server}:{tool} {decided}: {result}");
            if accepted {
                assert_eq!(result["isError"], false, "{case}");
                assert_eq!(
                    fixture.log.ops()[1]["final"]["arguments"],
                    json!({"q": 1, "parent_session_id": CALLER_SESSION}),
                    "{case}"
                );
            } else {
                assert_eq!(
                    text(&result),
                    "Error: the call ran; dispatch identity mismatch",
                    "{case}"
                );
                assert_eq!(fixture.log.events(), ["op before", "endpoint"], "{case}");
            }
        }
    });
}

/// A dispatched reply in another session or project than the call's authorized scope
/// answers `DISPATCH_SCOPE_MISMATCH` with the one handler effect, no after phase, nothing
/// stored and no lease.
#[test]
fn a_reply_in_another_pair_answers_dispatch_scope_mismatch() {
    fn other_session(reply: &mut Value) {
        reply["effective_session_id"] = json!(OTHER_SESSION);
    }
    fn other_project(reply: &mut Value) {
        reply["project_id"] = json!(OTHER_PROJECT);
    }
    let hub = Hub::start();
    hub.runtime.block_on(async {
        // A large success would be stored, and an argument refusal with a schema would
        // latch a lease, if either were read before the pair check.
        let results = [
            json!({
                "success": false, "error": "fixture invalid arguments",
                "error_code": "INVALID_ARGUMENTS", "schema": {"type": "object"},
            }),
            json!({"success": true, "text": "z".repeat(LARGE)}),
        ];
        for (tweak, result) in [other_session as fn(&mut Value), other_project]
            .into_iter()
            .flat_map(|tweak| results.iter().map(move |result| (tweak, result.clone())))
        {
            let fixture = Fixture::new(&hub, true).await;
            fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
            fixture.endpoint(Ep::Echo(result, tweak));
            let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
            assert_eq!(
                fixture.log.leases.load(Ordering::SeqCst),
                0,
                "no lease latched"
            );
            assert_eq!(
                text(&result),
                "Error: the call ran; dispatch scope mismatch"
            );
            assert_eq!(fixture.log.events(), ["op before", "endpoint"]);
        }
    });
    assert!(hub.stored().is_empty());
}

/// An endpoint that cannot be reached answers the typed backend-unavailable failure.
#[test]
fn an_unreachable_endpoint_answers_backend_unavailable() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let closed = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port to close");
        let address = closed.local_addr().expect("its address");
        drop(closed);
        let fixture = Fixture::with(&hub, true, Some(address)).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        let (_, result) = fixture.call(REMOTE, "remote_tool", json!({}), None).await;
        assert_eq!(text(&result), "Error: the MCP backend is unavailable");
        assert_eq!(fixture.log.events(), ["op before"]);
    });
}

/// A Native `/mcp` call is completed: the after phase runs after the dispatch, then the
/// large result is offloaded into the scope's dispatch project. The handler is given the
/// scope's session and dispatch project, not the project the call names.
#[test]
fn a_native_mcp_call_runs_the_after_phase_and_offload_with_the_scope_pair() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(allow(NATIVE, "large_tool", json!({}), json!({})));
        let (_, result) = fixture
            .call(NATIVE, "large_tool", json!({}), Some(OTHER_PROJECT))
            .await;
        let envelope = parsed(&result);
        assert_eq!(envelope["offloaded"], json!(true), "{result}");
        assert_eq!(
            fixture.log.events(),
            ["op before", "native large_tool", "op after"]
        );
        assert_eq!(fixture.phases(), ["before", "after"]);
        let handed = fixture.log.handed();
        assert_eq!(
            (handed[0].0.clone(), handed[0].1.clone()),
            (
                Some(CALLER_SESSION.to_owned()),
                Some(DISPATCH_PROJECT.to_owned())
            )
        );
    });
    assert_eq!(
        hub.stored(),
        [(
            DISPATCH_PROJECT.to_owned(),
            NATIVE.to_owned(),
            "large_tool".to_owned()
        )]
    );
}

/// The first `evaluate_spawn` of a fresh production registry, naming a pipeline, answers
/// natively with no connection to Python's endpoint and nothing relayed to its backend. The
/// policy's own two worker phases run as for every Native call. The compiled default routes
/// the same call to the endpoint, which shows that the fixture counts such a call.
#[test]
fn a_cold_native_evaluate_spawn_makes_no_python_call() {
    const AGENTS: &str = "gobby-agents";
    const PREVIEW: &str = "evaluate_spawn";
    const PIPELINE: &str = "synthetic-cold-preview";
    let hub = Hub::start();
    let home = tempfile::tempdir().expect("an isolated Gobby home");
    hub.runtime.block_on(async {
        PipelineStore::from_shared_pool(Arc::clone(&hub.pool))
            .create(CreateDefinition {
                project_id: None,
                name: PIPELINE.to_owned(),
                description: None,
                enabled: true,
                version: "1.0".to_owned(),
                definition_json: json!({
                    "name": PIPELINE,
                    "type": "pipeline",
                    "steps": [{"id": "only", "exec": "synthetic echo"}],
                }),
                canvas_json: None,
                source: DefinitionSource::Installed,
                tags: None,
            })
            .await
            .expect("seed the synthetic pipeline");
        let arguments = json!({"workflow": PIPELINE});
        let fixture = async |native: bool| {
            let registry =
                mcp_spawn_preview::registry(Arc::clone(&hub.pool), home.path().to_owned());
            let backend = if native {
                Backend::Native
            } else {
                BackendTable::compiled_default(&registry).backend(AGENTS, PREVIEW)
            };
            let entries = vec![(ToolKey::new(AGENTS, PREVIEW), backend)];
            Fixture::over(&hub, registry, entries, Arc::default(), true, None, false).await
        };
        let calls = |fixture: &Fixture| {
            (
                fixture.log.connections.load(Ordering::SeqCst),
                fixture.sends().len(),
                fixture.relayed.lock().expect("the relayed calls").len(),
            )
        };

        let native = fixture(true).await;
        native.decide(allow(AGENTS, PREVIEW, arguments.clone(), json!({})));
        let (status, result) = native.call(AGENTS, PREVIEW, arguments.clone(), None).await;
        assert_eq!(
            (status, &result["isError"]),
            (200, &json!(false)),
            "{result}"
        );
        let evaluation = &parsed(&result)["workflow_evaluation"];
        assert_eq!(
            (&evaluation["valid"], &evaluation["items"][0]["code"]),
            (&json!(true), &json!("PIPELINE_TYPE")),
            "{result}"
        );
        assert_eq!(native.log.events(), ["op before", "op after"]);
        assert_eq!(calls(&native), (0, 0, 0));

        let proxied = fixture(false).await;
        proxied.decide(ticketed(AGENTS, PREVIEW, arguments.clone()));
        proxied.endpoint(Ep::Echo(json!({"success": true}), untouched));
        let (_, result) = proxied.call(AGENTS, PREVIEW, arguments, None).await;
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(calls(&proxied), (1, 1, 0));
    });
}

/// For a session with no project the policy's dispatch project is the explicit one the call
/// names, and the handler is given exactly that project.
#[test]
fn a_native_mcp_call_for_a_session_with_no_project_hands_the_explicit_project() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub, true).await;
        fixture.decide(allow(
            NATIVE,
            "native_tool",
            json!({}),
            json!({"dispatch_project_id": OTHER_PROJECT}),
        ));
        let (_, result) = fixture
            .call(NATIVE, "native_tool", json!({}), Some(OTHER_PROJECT))
            .await;
        assert_eq!(result["isError"], false, "{result}");
        let handed = fixture.log.handed();
        assert_eq!(
            (handed[0].0.clone(), handed[0].1.clone()),
            (
                Some(CALLER_SESSION.to_owned()),
                Some(OTHER_PROJECT.to_owned())
            )
        );
        assert_eq!(fixture.phases(), ["before", "after"]);
    });
}
