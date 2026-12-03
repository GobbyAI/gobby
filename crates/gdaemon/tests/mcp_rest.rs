//! The REST tool routes on the native mount, against a scripted worker and a stand-in for
//! Python that serves both the compatibility endpoint and Python's own routes.
//!
//! Every case drives a real front door. The native mount's gateway is built from the
//! production constructors: the preflight as the Native policy, the resolving preflight and
//! the endpoint client as the Proxy backend, and completion over the isolated test hub. A
//! Native fixture server is compiled Native; a Proxy fixture server has no entry, so its
//! tools are Proxy.
//!
//! - The rows claim exactly the five REST paths, percent-encoded segments included, and the
//!   Proxy mount answers them as a front door without the gateway does.
//! - A caller class with no outbound form, a body Python alone reads, and a pass-running
//!   Native call with no caller session relay whole; the list routes relay whole.
//! - A call takes the route's own checks, then the caller context from the endpoint where
//!   it needs one, then the call entry: the policy pass only where it runs, the dispatch,
//!   completion, and Python's REST shapes and counters.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::json::Json;
use gobby_core::json::{COMPACT, dumps};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_core::telemetry::{SampleValue, Telemetry};
use gobby_core::tool_error_text::extract_error_snippet;
use gobby_core::tool_results::config::OffloadConfig;
use gobby_core::tool_results::envelope::{Serialized, too_large_envelope};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, Retire};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::compat_client::{
    COMPAT_CALL_PATH, CallReq, CompatClient, DecidedPair, PreparedTicket,
};
use gobby_daemon::mcp::dispatch::PreDispatch;
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{Preflight, WorkerHandle};
use gobby_daemon::mcp::rest::CALL_PATH;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::surface::GatewayMount;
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

use crate::fixture_database::migrated_database;
use crate::mcp_intercept::{CALLER_PROJECT, CALLER_SESSION, FixedKey, auth};
use crate::mcp_mount::CLASS_A_USER;
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// The Native fixture server and the Proxy fixture server, which has no entry.
const NATIVE: &str = "fixture-rest-native";
const REMOTE: &str = "fixture-rest-remote";
/// Python's brief of each Native fixture tool: its one-sentence description.
const NATIVE_BRIEF: &str = "A REST fixture tool";
/// Python's proxy namespace, which names no real server.
const NAMESPACE: &str = "gobby";
const KEY: &str = "fixture-rest-key";
/// The project the op and the endpoint answer as the dispatch project.
const DISPATCH_PROJECT: &str = "4b000000-0000-4000-8000-0000000000cc";
/// A project only the endpoint names.
const OTHER_PROJECT: &str = "4b000000-0000-4000-8000-0000000000ee";
/// The session an agent bearer is bound to.
pub(crate) const AGENT_SESSION: &str = "4b000000-0000-4000-8000-0000000000ab";
/// The machine the agent bearer names.
const AGENT_MACHINE: &str = "4c000000-0000-4000-8000-0000000000dd";
const TICKET: &str = "fixture-rest-ticket";
/// Characters in a large result: over the default offload threshold.
const LARGE: usize = 20_000;
/// The tool timeout a Proxy call is sent with when none is configured: the contract's.
const DEFAULT_TOOL_TIMEOUT: f64 = 30.0;
const WRAPPER: &str = "x-gobby-mcp-wrapper-protocol-version";
const CLI_INTERNAL: &str = "x-gobby-cli-internal";
const BREAK_GLASS: &str = "fixture-rest-break-glass";
pub(crate) const SIGNING_KEY: [u8; 32] = [13; 32];
const FORGING_KEY: [u8; 32] = [14; 32];
/// A loopback peer, which break-glass needs.
const PEER: &str = "127.0.0.1:4000";
const COMPAT_PREFIX: &str = "/api/internal/mcp-compat/";
const CONTEXT_PATH: &str = "/api/internal/mcp-compat/tools/context";
const MIB: usize = 1024 * 1024;

/// What one Native handler was given: its session, its project and its arguments.
type Handed = (Option<String>, Option<String>, Value);

/// Every fixture part writes one ordered log: op frames, context requests, endpoint calls,
/// relays to Python's routes and Native dispatches, and what each received.
#[derive(Default)]
struct Log {
    events: Mutex<Vec<String>>,
    ops: Mutex<Vec<Value>>,
    contexts: Mutex<Vec<Value>>,
    sends: Mutex<Vec<Value>>,
    relays: Mutex<Vec<(String, String, String)>>,
    handed: Mutex<Vec<Handed>>,
    intents: Mutex<Vec<Option<String>>>,
    /// The principal each Native handler was given.
    principals: Mutex<Vec<Option<String>>>,
    /// Each server a native list observed, with the session it was observed for.
    listed: Mutex<Vec<(String, String)>>,
    leases: AtomicUsize,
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

    fn contexts(&self) -> Vec<Value> {
        self.contexts.lock().expect("the context log").clone()
    }

    fn sends(&self) -> Vec<Value> {
        self.sends.lock().expect("the send log").clone()
    }

    fn relays(&self) -> Vec<(String, String, String)> {
        self.relays.lock().expect("the relay log").clone()
    }

    fn handed(&self) -> Vec<Handed> {
        self.handed.lock().expect("the handed log").clone()
    }

    fn listed(&self) -> Vec<(String, String)> {
        self.listed.lock().expect("the listed log").clone()
    }

    /// The intent each Native dispatch's tool context carried.
    fn intents(&self) -> Vec<Option<String>> {
        self.intents.lock().expect("the intent log").clone()
    }

    /// The principal each Native dispatch's tool context carried.
    fn principals(&self) -> Vec<Option<String>> {
        self.principals.lock().expect("the principal log").clone()
    }

    fn phases(&self) -> Vec<String> {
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
enum Ctx {
    /// The caller session, with the fixture's caller and dispatch projects.
    Session(Option<&'static str>),
    /// Python's own refusal, raised through the endpoint.
    Status(u16, Value),
    /// `status` and `body` as they stand, after `delay`.
    Raw(Duration, u16, Value),
}

/// What the endpoint's call route answers.
enum Ep {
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
    (status, body, Duration::ZERO)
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

/// The Native fixture tools, with [`CONFIG_WRITE`] among them when the flag is set.
struct Family(Arc<Log>, bool);

/// The synthetic configuration write a configuring fixture adds to the Native server.
const CONFIG_WRITE: &str = "config_write";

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
            move |context: ToolContext, arguments: Value| {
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
                let result = answer(&arguments, context.principal.as_deref());
                async move { Ok(result) }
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
            .chain(self.1.then(|| {
                Family::tool(&self.0, CONFIG_WRITE, |_, principal| {
                    config_write(principal)
                })
            }))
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

    fn rows(&self, sql: &str) -> Vec<Vec<String>> {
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
    fn configure(&self, key: &str, value: &Value) {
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
    fn class_a_session(&self, token: &str) {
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
    fn open_tool_errors(&self) -> Vec<Vec<String>> {
        self.rows(
            "SELECT session_id::text, (variables->'open_tool_errors')::text \
             FROM session_variables WHERE variables ? 'open_tool_errors' ORDER BY session_id",
        )
    }

    /// Every stored result: its project, server and tool.
    fn stored(&self) -> Vec<Vec<String>> {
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
fn door_over(
    python: SocketAddr,
    context: Option<gobby_core::family::FamilyContext>,
    mount: Option<GatewayMount>,
    home: &tempfile::TempDir,
    cookies: Option<Arc<SessionCookieVerifier>>,
) -> FrontDoor {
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
    let families = match mount {
        Some(mount) => mount.families(FAMILIES),
        None => FAMILIES.to_vec(),
    };
    let routes = RouteTable::new(&families, &BTreeMap::new(), &state);
    FrontDoor::new(state, routes)
}

struct Fixture {
    door: FrontDoor,
    /// The stand-in for Python the door relays to.
    python: SocketAddr,
    log: Arc<Log>,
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
    async fn new(hub: &Hub) -> Self {
        Self::mounted(hub, GatewayMount::Native).await
    }

    async fn mounted(hub: &Hub, mount: GatewayMount) -> Self {
        Self::built(hub, mount, None, false).await
    }

    /// The native mount with the endpoint client's `slack` over a call's tool timeout and
    /// `route` deadline scaled down from 5 s and 30 s.
    async fn scaled(hub: &Hub, slack: Duration, route: Duration) -> Self {
        Self::built(hub, GatewayMount::Native, Some((slack, route)), false).await
    }

    /// The native mount with [`CONFIG_WRITE`] compiled Native and class A cookies verified
    /// against the hub.
    async fn configuring(hub: &Hub) -> Self {
        Self::built(hub, GatewayMount::Native, None, true).await
    }

    async fn built(
        hub: &Hub,
        mount: GatewayMount,
        deadlines: Option<(Duration, Duration)>,
        config_write: bool,
    ) -> Self {
        let log = Arc::new(Log::default());
        let worker = Worker {
            log: Arc::clone(&log),
            before: Arc::default(),
            armed: Arc::default(),
        };
        let (driver, client) = worker.generation(7);
        let (publish, current) = watch::channel(Some(client));
        let registry = ToolRegistry::new(vec![Box::new(Family(Arc::clone(&log), config_write))])
            .expect("the fixture family composes");
        let entries = ["native_tool", "large_tool", "failing_tool", CONFIG_WRITE]
            .into_iter()
            .filter(|tool| config_write || *tool != CONFIG_WRITE)
            .map(|tool| (ToolKey::new(NATIVE, tool), Backend::Native));
        let policy = Arc::new(Preflight::new(WorkerHandle::new(current.clone())));
        let table = BackendTable::new(entries, Some(policy as Arc<dyn PreDispatch>))
            .expect("Native entries build with the preflight bound");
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
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(crate::mcp_intercept::FixtureSessions),
        )
        .with_leases(Arc::new(Leases::new(Arc::new(CountingLeases(Arc::clone(
            &log,
        ))))))
        .with_post_dispatch(serve_completion(
            WorkerHandle::new(current.clone()),
            Arc::clone(&hub.pool),
        ))
        .with_proxy(serve_proxy(WorkerHandle::new(current), client));
        let mut extensions = Extensions::new();
        extensions.insert(tools);
        let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let mut handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
        handles.serve_pool = Some(Arc::clone(&hub.pool));
        let context = handles.install(extensions, mount, no_node_name()).await;
        let home = credential_home();
        Self {
            door: door_over(
                address,
                Some(context),
                Some(mount),
                &home,
                config_write.then(|| Arc::new(SessionCookieVerifier::new(Arc::clone(&hub.pool)))),
            ),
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

    fn decide(&self, reply: Value) {
        self.worker
            .before
            .lock()
            .expect("the script")
            .push_back(reply);
    }

    fn context(&self, step: Ctx) {
        self.script
            .contexts
            .lock()
            .expect("the context script")
            .push_back(step);
    }

    /// Python's own route `METHOD target` answers `status` and `body`.
    fn route(&self, request: &str, status: u16, body: Value) {
        self.script
            .routes
            .lock()
            .expect("the route script")
            .insert(request.to_owned(), (status, body));
    }

    fn endpoint(&self, step: Ep) {
        self.script
            .calls
            .lock()
            .expect("the call script")
            .push_back(step);
    }

    /// Publishes a new worker generation while the next before phase is answered.
    fn replace_while_deciding(&self) {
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

    async fn send(&self, request: &Req) -> Reply {
        send(&self.door, request).await
    }
}

// ---------------------------------------------------------------------------------------
// Requests and answers.

/// A REST request under construction: by default from an API key.
#[derive(Clone)]
struct Req {
    method: Method,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn new(method: Method, target: &str) -> Self {
        Self {
            method,
            target: target.to_owned(),
            headers: vec![
                ("host".into(), "127.0.0.1:60887".into()),
                ("content-type".into(), "application/json".into()),
                (
                    "authorization".into(),
                    format!("Bearer {}", api_key_format::generate()),
                ),
            ],
            body: Vec::new(),
        }
    }

    fn get(target: &str) -> Self {
        Self::new(Method::GET, target)
    }

    fn post(target: &str, body: &Value) -> Self {
        Self::new(Method::POST, target).raw(body.to_string().as_bytes())
    }

    /// `POST /api/mcp/tools/call` naming `server:tool` with `arguments`.
    fn call(server: &str, tool: &str, arguments: Value) -> Self {
        Self::post(
            "/api/mcp/tools/call",
            &json!({"server_name": server, "tool_name": tool, "arguments": arguments}),
        )
    }

    /// `POST /api/mcp/{server}/tools/{tool}` with `arguments` as the body.
    fn per_tool(server: &str, tool: &str, arguments: Value) -> Self {
        Self::post(&format!("/api/mcp/{server}/tools/{tool}"), &arguments)
    }

    fn set(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(header, _)| header != name);
        self.headers.push((name.into(), value.into()));
        self
    }

    fn without(mut self, name: &str) -> Self {
        self.headers.retain(|(header, _)| header != name);
        self
    }

    fn raw(mut self, body: &[u8]) -> Self {
        self.body = body.to_vec();
        self
    }

    /// The same request from the agent bearer bound to [`AGENT_SESSION`], with the identity
    /// headers these routes bind.
    fn agent(self) -> Self {
        self.set("authorization", &agent_bearer(&SIGNING_KEY))
            .set("x-gobby-session-id", AGENT_SESSION)
            .set("x-gobby-caller-project-id", CALLER_PROJECT)
    }

    /// The same request carrying the wrapper marker.
    fn wrapped(self) -> Self {
        self.set(WRAPPER, "1")
    }

    fn build(&self) -> Request<Body> {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(self.target.as_str())
            .body(Body::from(self.body.clone()))
            .expect("a request");
        let headers = request.headers_mut();
        for (name, value) in &self.headers {
            headers.append(
                HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                HeaderValue::from_str(value).expect("a header value"),
            );
        }
        if !self.body.is_empty() {
            headers.insert("content-length", HeaderValue::from(self.body.len()));
        }
        request
    }
}

/// An answer's status and body, with the body read as JSON where it is JSON.
#[derive(Clone, Debug, PartialEq)]
struct Reply {
    status: u16,
    body: Value,
}

async fn send(door: &FrontDoor, request: &Req) -> Reply {
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
    let response = tokio::time::timeout(
        Duration::from_secs(60),
        door.handle(request.build(), peer, false),
    )
    .await
    .expect("the door answers within a minute");
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .map(|body| body.to_bytes())
        .unwrap_or_default();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    Reply { status, body }
}

fn ok(body: Value) -> Reply {
    Reply { status: 200, body }
}

/// Python's answer to a relayed request.
fn relayed(method: &Method, target: &str) -> Reply {
    ok(json!({"relayed": format!("{method} {target}")}))
}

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
    if let (Value::Object(reply), Value::Object(extra)) = (&mut reply, extra) {
        reply.extend(extra);
    }
    reply
}

fn ticketed(server: &str, tool: &str, arguments: Value) -> Value {
    allow(server, tool, arguments, json!({"ticket": TICKET}))
}

/// The value of counter `name` under the gateway's family label.
fn counter(name: &str) -> u64 {
    Telemetry::global()
        .snapshot()
        .iter()
        .find(|sample| {
            sample.name == name
                && sample
                    .labels
                    .iter()
                    .any(|(key, value)| *key == "family" && value == "mcp_gateway")
        })
        .map_or(0, |sample| match sample.value {
            SampleValue::Counter(total) => total,
            _ => 0,
        })
}

fn counters() -> [u64; 3] {
    [
        counter("mcp_tool_calls_total"),
        counter("mcp_tool_calls_succeeded_total"),
        counter("mcp_tool_calls_failed_total"),
    ]
}

// ---------------------------------------------------------------------------------------
// Claims and dormancy.

/// The five REST routes, as the method and a path each claims, percent-encoded segments
/// included.
fn claimed_requests() -> Vec<(Method, &'static str)> {
    vec![
        (Method::GET, "/api/mcp/tools"),
        (Method::POST, "/api/mcp/tools/call"),
        (Method::POST, "/api/mcp/tools/schema"),
        (Method::GET, "/api/mcp/fixture/tools"),
        (Method::GET, "/api/mcp/tools/tools"),
        (Method::GET, "/api/mcp/%66ixture/tools"),
        (Method::POST, "/api/mcp/fixture/tools/probe"),
        (Method::POST, "/api/mcp/fixture/tools/%70robe"),
    ]
}

/// Paths beside the five that no REST row claims.
fn unclaimed_requests() -> Vec<(Method, &'static str)> {
    vec![
        (Method::GET, "/api/mcp/servers"),
        (Method::POST, "/api/mcp/tools/recommend"),
        (Method::POST, "/api/mcp/tools/search"),
        (Method::POST, "/api/mcp/tools/embed"),
        (Method::POST, "/api/mcp/tools"),
        (Method::GET, "/api/mcp/tools/call"),
        (Method::POST, "/api/mcp/fixture/tools"),
        (Method::GET, "/api/mcp/fixture/tools/probe"),
        (Method::POST, "/api/mcp/fixture/tools/probe/extra"),
        (Method::POST, "/api/mcp/a%2Fb/tools/probe"),
        (Method::GET, "/api/mcp/a/b/tools"),
    ]
}

/// On the native mount the rows claim exactly the five REST paths, percent-encoded
/// segments included: a forged agent bearer is refused there by the front door with
/// nothing relayed, and every path beside them reaches Python's routes.
#[test]
fn the_rest_rows_claim_exactly_the_five_paths() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let forged = agent_bearer(&FORGING_KEY);
        let mut observed = Vec::new();
        for (method, path) in claimed_requests().into_iter().chain(unclaimed_requests()) {
            let request = Req::new(method.clone(), path)
                .set("authorization", &forged)
                .raw(b"{}");
            let before = fixture.log.relays().len();
            let reply = fixture.send(&request).await;
            let relays = fixture.log.relays().len() - before;
            observed.push((method.to_string(), path, reply.status == 401, relays));
        }
        let expected: Vec<(String, &str, bool, usize)> = claimed_requests()
            .into_iter()
            .map(|(method, path)| (method.to_string(), path, true, 0))
            .chain(
                unclaimed_requests()
                    .into_iter()
                    .map(|(method, path)| (method.to_string(), path, false, 1)),
            )
            .collect();
        assert_eq!(observed, expected);
    });
}

/// The compiled Proxy mount registers no REST row: each of the five routes answers as a
/// front door without the gateway answers it, relayed to Python whole.
#[test]
fn the_proxy_mount_answers_the_five_routes_as_a_door_without_the_gateway() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::mounted(&hub, GatewayMount::Proxy).await;
        let home = credential_home();
        let bare = door_over(fixture.python, None, None, &home, None);
        let requests = [
            Req::get("/api/mcp/tools"),
            Req::call(REMOTE, "remote_tool", json!({})),
            Req::post(
                "/api/mcp/tools/schema",
                &json!({"server_name": NATIVE, "tool_name": "native_tool"}),
            ),
            Req::get(&format!("/api/mcp/{NATIVE}/tools")),
            Req::per_tool(NATIVE, "native_tool", json!({"a": 1})),
        ];
        let mut observed = Vec::new();
        let mut expected = Vec::new();
        for request in &requests {
            observed.push(fixture.send(request).await);
            expected.push(send(&bare, request).await);
        }
        assert_eq!(observed, expected);
        assert!(
            observed
                .iter()
                .zip(&requests)
                .all(|(reply, request)| *reply == relayed(&request.method, &request.target)),
            "{observed:?}"
        );
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
        assert_eq!(fixture.log.handed(), Vec::<Handed>::new());
    });
}

// ---------------------------------------------------------------------------------------
// Whole relays.

/// The list routes answer Python's own list with the Native entries overlaid (R17):
/// - each Native entry Python lists takes the registry's name and brief in Python's place;
/// - the Native tools Python does not list follow in registry order;
/// - `tool_count` counts them all.
///
/// A server Python does not know, by its 404 or its internal not-found, is listed by its
/// Native entries alone. A caller under enforcement has that server recorded as listed, as
/// Python records a server it lists.
///
/// These stand as Python gave them:
/// - a server with no Native entry;
/// - a caller with no outbound form;
/// - a metrics listing;
/// - any answer in another shape.
#[test]
fn the_list_routes_overlay_native_entries_on_pythons_answer() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let native = |name: &str| json!({"name": name, "brief": NATIVE_BRIEF});
        let all_native = || {
            json!([
                native("native_tool"),
                native("large_tool"),
                native("failing_tool")
            ])
        };
        let one = format!("/api/mcp/{NATIVE}/tools");
        let python_one = json!({
            "success": true,
            "tools": [{"name": "py_only", "brief": "p"}, {"name": "native_tool", "brief": "q"}],
            "tool_count": 2,
        });
        fixture.route(&format!("GET {one}"), 200, python_one.clone());
        let unknown = format!("{one}?probe=unknown");
        let not_known = format!("Unknown MCP server: '{NATIVE}'");
        let not_known = json!({"detail": {"success": false, "error": not_known}});
        fixture.route(&format!("GET {unknown}"), 404, not_known);
        let internal = format!("{one}?probe=internal");
        let not_internal = format!("Internal server '{NATIVE}' not found");
        let not_internal = json!({"success": false, "error": not_internal});
        fixture.route(&format!("GET {internal}"), 200, not_internal);
        let odd = format!("{one}?probe=odd");
        let python_odd = json!({"success": false, "error": "something else"});
        fixture.route(&format!("GET {odd}"), 200, python_odd.clone());
        let python_all = json!({"success": true, "tools": {
            REMOTE: [{"name": "remote_tool", "brief": "r"}],
            NATIVE: [{"name": "large_tool", "brief": "q"}],
        }});
        fixture.route("GET /api/mcp/tools", 200, python_all.clone());
        let no_metrics = "/api/mcp/tools?include_metrics=False";
        fixture.route(&format!("GET {no_metrics}"), 200, python_all);
        let filtered = format!("/api/mcp/tools?server_filter={NATIVE}");
        fixture.route(
            &format!("GET {filtered}"),
            200,
            json!({"success": true, "tools": {}}),
        );
        fixture.context(Ctx::Session(Some(AGENT_SESSION)));
        let break_glass = Req::get(&one)
            .without("authorization")
            .set("x-gobby-break-glass", BREAK_GLASS);
        let metrics = "/api/mcp/tools?include_metrics=true";
        let remote = format!("/api/mcp/{REMOTE}/tools");
        let mut replies = Vec::new();
        for request in [
            Req::get(&one),
            Req::get(&unknown).agent(),
            Req::get(&internal),
            Req::get("/api/mcp/tools"),
            Req::get(no_metrics),
            Req::get(&filtered),
            Req::get(&odd),
            break_glass,
            Req::get(metrics),
            Req::get(&remote),
        ] {
            replies.push(fixture.send(&request).await);
        }
        let alone = json!({"success": true, "tools": all_native(), "tool_count": 3});
        let every = ok(json!({"success": true, "tools": {
            REMOTE: [{"name": "remote_tool", "brief": "r"}],
            NATIVE: [native("large_tool"), native("native_tool"), native("failing_tool")],
        }}));
        assert_eq!(
            replies,
            [
                ok(json!({
                    "success": true,
                    "tools": [
                        {"name": "py_only", "brief": "p"},
                        native("native_tool"),
                        native("large_tool"),
                        native("failing_tool"),
                    ],
                    "tool_count": 4,
                })),
                ok(alone.clone()),
                ok(alone),
                every.clone(),
                every,
                ok(json!({"success": true, "tools": {NATIVE: all_native()}})),
                ok(python_odd),
                ok(python_one),
                relayed(&Method::GET, metrics),
                relayed(&Method::GET, &remote),
            ]
        );
        assert_eq!(
            fixture.log.listed(),
            [(AGENT_SESSION.to_owned(), NATIVE.to_owned())]
        );
        assert_eq!(fixture.log.contexts().len(), 1);
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
    });
}

/// An enforced per-server list asks for the caller's session only when the Native entries
/// answer alone, which is the one case that records a listed server. With the context route
/// unavailable, Python's own list still answers, overlaid, and never the typed 503.
#[test]
fn an_enforced_list_python_answers_needs_no_caller_context() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let one = format!("/api/mcp/{NATIVE}/tools");
        fixture.route(
            &format!("GET {one}"),
            200,
            json!({"success": true, "tools": [{"name": "py_only", "brief": "p"}], "tool_count": 1}),
        );
        fixture.context(Ctx::Raw(
            Duration::ZERO,
            200,
            json!({"compat": 1, "session_id": 7}),
        ));
        let mut replies = Vec::new();
        for request in [Req::get(&one).wrapped(), Req::get(&one).agent()] {
            replies.push(fixture.send(&request).await);
        }
        let native = |name: &str| json!({"name": name, "brief": NATIVE_BRIEF});
        let listed = ok(json!({
            "success": true,
            "tools": [
                {"name": "py_only", "brief": "p"},
                native("native_tool"),
                native("large_tool"),
                native("failing_tool"),
            ],
            "tool_count": 4,
        }));
        assert_eq!(replies, [listed.clone(), listed]);
        assert_eq!(fixture.log.contexts().len(), 0);
        assert_eq!(fixture.log.listed(), Vec::<(String, String)>::new());
    });
}

/// A break-glass caller (no outbound form) and a body Python alone reads relay whole:
/// invalid JSON, a body that is not an object, and a server named by id. None of them
/// reaches the endpoint or the worker.
#[test]
fn list_routes_break_glass_and_python_only_bodies_relay_whole() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let break_glass = |request: Req| {
            request
                .without("authorization")
                .set("x-gobby-break-glass", BREAK_GLASS)
        };
        let requests = [
            break_glass(Req::call(NATIVE, "native_tool", json!({}))),
            break_glass(Req::per_tool(NATIVE, "native_tool", json!({}))),
            Req::new(Method::POST, "/api/mcp/tools/call").raw(b"{not json"),
            Req::new(
                Method::POST,
                &format!("/api/mcp/{NATIVE}/tools/native_tool"),
            )
            .raw(b"[1, 2]"),
            Req::post(
                "/api/mcp/tools/call",
                &json!({"server_id": "fixture-id", "tool_name": "native_tool"}),
            ),
        ];
        let mut observed = Vec::new();
        for request in &requests {
            observed.push(fixture.send(request).await);
        }
        let expected: Vec<Reply> = requests
            .iter()
            .map(|request| relayed(&request.method, &request.target))
            .collect();
        assert_eq!(observed, expected);
        let bodies: Vec<String> = fixture.log.relays().into_iter().map(|r| r.2).collect();
        let sent: Vec<String> = requests
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect();
        assert_eq!(bodies, sent, "each relay carries its body unchanged");
        assert_eq!(
            (fixture.log.contexts().len(), fixture.log.phases().len()),
            (0, 0)
        );
        assert_eq!(fixture.log.handed(), Vec::<Handed>::new());
    });
}

/// A pass-running Native call whose caller context has no session is relayed whole after
/// the one context request, with no op frame and no dispatch.
#[test]
fn a_pass_running_native_call_with_no_session_relays_whole() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.context(Ctx::Session(None));
        let request = Req::call(NATIVE, "native_tool", json!({"a": 1})).wrapped();
        let reply = fixture.send(&request).await;
        assert_eq!(reply, relayed(&Method::POST, "/api/mcp/tools/call"));
        assert_eq!(
            fixture.log.events(),
            ["context", "relay POST /api/mcp/tools/call"]
        );
    });
}

/// The front door's typed 503 while the backend it relays to at `python` is down.
fn backend_unavailable(python: SocketAddr) -> Reply {
    Reply {
        status: 503,
        body: json!({"status": "unavailable", "backend": {"state": "down", "target": python.to_string()}}),
    }
}

/// A caller context that never arrives in time, or arrives malformed, answers the typed
/// unavailable on the call routes and the schema route: nothing relays, nothing is sent,
/// no op runs, and no call counter moves.
#[test]
fn a_failed_caller_context_answers_the_typed_unavailable_and_never_relays() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let route = Duration::from_millis(300);
        let fixture = Fixture::scaled(&hub, Duration::from_millis(100), route).await;
        let late = || Ctx::Raw(route * 4, 200, json!({"compat": 1, "session_id": null}));
        let malformed = || Ctx::Raw(Duration::ZERO, 200, json!({"compat": 1, "session_id": 7}));
        let schema = json!({"server_name": NATIVE, "tool_name": "native_tool"});
        let requests = [
            (
                late(),
                Req::call(NATIVE, "native_tool", json!({})).wrapped(),
            ),
            (malformed(), Req::call(NATIVE, "native_tool", json!({}))),
            (
                late(),
                Req::per_tool(REMOTE, "remote_tool", json!({})).wrapped(),
            ),
            (
                malformed(),
                Req::per_tool(REMOTE, "remote_tool", json!({})).agent(),
            ),
            (late(), Req::post("/api/mcp/tools/schema", &schema)),
            (
                malformed(),
                Req::post("/api/mcp/tools/schema", &schema).wrapped(),
            ),
        ];
        let start = counters();
        let mut observed = Vec::new();
        for (step, request) in requests {
            fixture.context(step);
            observed.push(fixture.send(&request).await);
        }
        let moved: Vec<u64> = counters().iter().zip(start).map(|(e, s)| e - s).collect();
        assert_eq!(observed, vec![backend_unavailable(fixture.python); 6]);
        assert_eq!(moved, [0, 0, 0]);
        assert_eq!(fixture.log.events(), vec!["context"; 6]);
    });
}

/// An unmarked Proxy call asks the context for Python's server checks alone, so a context
/// that is late, malformed or refused asks nothing of it: the call goes to the endpoint as
/// it would with no context, and Python's answer stands.
#[test]
fn a_failed_server_check_context_leaves_an_unmarked_proxy_call_to_the_endpoint() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let route = Duration::from_millis(300);
        let fixture = Fixture::scaled(&hub, Duration::from_millis(100), route).await;
        let refused = json!({"detail": "Agent run identity mismatch"});
        for step in [
            Ctx::Raw(route * 4, 200, json!({"compat": 1, "session_id": null})),
            Ctx::Raw(Duration::ZERO, 200, json!({"compat": 1, "session_id": 7})),
            Ctx::Status(403, refused),
        ] {
            fixture.context(step);
            fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true, "n": 1})));
        }
        let mut replies = Vec::new();
        for _ in 0..3 {
            let request = Req::call(REMOTE, "remote_tool", json!({}));
            replies.push(fixture.send(&request).await);
        }
        assert_eq!(replies, vec![ok(json!({"success": true, "n": 1})); 3]);
        assert_eq!(fixture.log.events(), ["context", "endpoint"].repeat(3));
    });
}

/// A pass-running Proxy call whose caller context has no session is not relayed: it takes
/// the Proxy path, its op is asked with no session, and the endpoint is sent the decision.
#[test]
fn a_pass_running_proxy_call_with_no_session_takes_the_endpoint_path() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.context(Ctx::Session(None));
        let mut decided = ticketed(REMOTE, "remote_tool", json!({"q": 1}));
        decided["effective_session_id"] = Value::Null;
        fixture.decide(decided);
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true, "n": 2})));
        let reply = fixture
            .send(&Req::call(REMOTE, "remote_tool", json!({"q": 1})).wrapped())
            .await;
        assert_eq!(reply, ok(json!({"success": true, "n": 2})));
        assert_eq!(
            fixture.log.events(),
            ["context", "op before", "endpoint", "op after"]
        );
        let op = &fixture.log.ops()[0];
        assert_eq!(
            (op.get("session_id"), &op["project_id"]),
            (None, &json!(CALLER_PROJECT))
        );
        assert_eq!(
            fixture.log.sends()[0]["decided"],
            json!({"session_id": null, "project_id": CALLER_PROJECT})
        );
    });
}

// ---------------------------------------------------------------------------------------
// The route's own checks.

/// The call routes' own refusals, with nothing sent:
/// - a non-boolean `offload`;
/// - a call that names no server or no tool;
/// - an inbound body over 16 MiB, on each POST route.
///
/// A stale wrapper calling a wait tool gets Python's mismatch result on both call routes.
#[test]
fn the_call_routes_answer_their_own_refusals_with_nothing_sent() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let detail = |error: &str| json!({"detail": {"success": false, "error": error}});
        let required = "Required fields: server_name or server_id, and tool_name";
        let oversized = vec![b' '; 16 * MIB + 1];
        let too_large = Reply {
            status: 413,
            body: json!({"detail": "Request body too large"}),
        };
        let stale = ok(json!({
            "success": false,
            "error_code": "GOBBY_MCP_WRAPPER_STALE",
            "error": "Gobby MCP stdio wrapper protocol version is missing or \
                      incompatible. Restart the MCP client session before running \
                      wait tools.",
            "tool_name": "wait_for_output",
            "provided_wrapper_protocol_version": "0",
            "expected_wrapper_protocol_version": "1",
            "restart_required": true,
        }));
        let cases = [
            (
                Req::new(Method::POST, "/api/mcp/tools/schema").raw(&oversized),
                too_large.clone(),
            ),
            (
                Req::new(
                    Method::POST,
                    &format!("/api/mcp/{NATIVE}/tools/native_tool"),
                )
                .raw(&oversized),
                too_large.clone(),
            ),
            (
                Req::call(NATIVE, "wait_for_output", json!({})).set(WRAPPER, "0"),
                stale.clone(),
            ),
            (
                Req::post(
                    "/api/mcp/tools/call",
                    &json!({"server_name": NATIVE, "tool_name": "native_tool", "offload": "no"}),
                ),
                Reply {
                    status: 400,
                    body: detail("offload must be a boolean"),
                },
            ),
            (
                Req::post("/api/mcp/tools/call", &json!({"tool_name": "native_tool"})),
                Reply {
                    status: 400,
                    body: detail(required),
                },
            ),
            (
                Req::post("/api/mcp/tools/call", &json!({"server_name": NATIVE})),
                Reply {
                    status: 400,
                    body: detail(required),
                },
            ),
            (
                Req::new(Method::POST, "/api/mcp/tools/call").raw(&oversized),
                too_large,
            ),
            (
                Req::per_tool(NATIVE, "wait_for_output", json!({})).set(WRAPPER, "0"),
                stale,
            ),
        ];
        let mut observed = Vec::new();
        for (request, _) in &cases {
            observed.push(fixture.send(request).await);
        }
        let expected: Vec<Reply> = cases.iter().map(|(_, reply)| reply.clone()).collect();
        assert_eq!(observed, expected);
        assert_eq!(fixture.log.events(), Vec::<String>::new());
    });
}

/// What only Python reads relays whole, and Python's own answer is the answer, byte for
/// byte:
/// - a call body that is not JSON;
/// - a schema lookup that names no tool;
/// - a lookup of a tool the Native server does not register;
/// - names Python normalizes (padded, or in the wrapper's `mcp__` form).
///
/// None of them reaches the context route, the worker or the endpoint.
#[test]
fn pythons_own_route_answers_what_only_python_reads() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let refused = |error: &str| json!({"detail": {"success": false, "error": error}});
        let schema = json!({"type": "object", "properties": {}});
        let described = json!({
            "success": true, "name": "native_tool", "inputSchema": schema, "server": NATIVE,
        });
        let cases = [
            (
                Req::new(Method::POST, "/api/mcp/tools/call").raw(b"{not json"),
                400,
                refused("Invalid JSON: Expecting property name enclosed in double quotes"),
            ),
            (
                Req::post("/api/mcp/tools/schema", &json!({"server_name": NATIVE})),
                400,
                refused("Required fields: server_name or server_id, and tool_name"),
            ),
            (
                Req::post(
                    "/api/mcp/tools/schema",
                    &json!({"server_name": NATIVE, "tool_name": "no_such_tool"}),
                ),
                404,
                refused(&format!(
                    "Tool 'no_such_tool' not found on server '{NATIVE}'"
                )),
            ),
            (
                Req::post(
                    "/api/mcp/tools/schema",
                    &json!({"server_name": format!(" {NATIVE} "), "tool_name": "native_tool"}),
                ),
                200,
                described.clone(),
            ),
            (
                Req::post(
                    "/api/mcp/tools/schema",
                    &json!({
                        "server_name": NAMESPACE,
                        "tool_name": format!("mcp__{NATIVE}__native_tool"),
                    }),
                ),
                200,
                described,
            ),
        ];
        let mut observed = Vec::new();
        for (request, status, body) in &cases {
            fixture.route(
                &format!("{} {}", request.method, request.target),
                *status,
                body.clone(),
            );
            observed.push(fixture.send(request).await);
        }
        let expected: Vec<Reply> = cases
            .iter()
            .map(|(_, status, body)| Reply {
                status: *status,
                body: body.clone(),
            })
            .collect();
        assert_eq!(observed, expected);
        let bodies: Vec<String> = fixture.log.relays().into_iter().map(|r| r.2).collect();
        let sent: Vec<String> = cases
            .iter()
            .map(|(request, _, _)| String::from_utf8_lossy(&request.body).into_owned())
            .collect();
        assert_eq!(bodies, sent, "each relay carries its body unchanged");
        assert_eq!(
            (
                fixture.log.contexts().len(),
                fixture.log.phases().len(),
                fixture.log.sends().len()
            ),
            (0, 0, 0)
        );
    });
}

/// A tool a server does not register is no Native tool: the endpoint answers the call, and
/// its failure answers as Python's route shapes a failure, counted as failed.
#[test]
fn an_unknown_tool_on_a_native_server_answers_the_endpoints_failure() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let missing = json!({
            "success": false,
            "error": format!("Tool 'no_such_tool' not found on '{NATIVE}'"),
            "server_name": NATIVE, "tool_name": "no_such_tool",
        });
        fixture.endpoint(undispatched(NATIVE, "no_such_tool", missing.clone()));
        let (reply, counted) = moved(async {
            fixture
                .send(&Req::call(NATIVE, "no_such_tool", json!({})))
                .await
        })
        .await;
        assert_eq!(reply, ok(missing));
        assert_eq!(counted, [1, 0, 1]);
        assert_eq!(fixture.log.events(), ["endpoint"]);
        assert_eq!(fixture.log.handed(), Vec::<Handed>::new());
    });
}

/// A family whose Template and Segment rows overlap the REST rows.
struct Overlapping;

static OVERLAPPING: Overlapping = Overlapping;

const fn overlapping(method: Option<Method>, path: PathMatch) -> RouteClaim {
    RouteClaim {
        method,
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static OVERLAPPING_CLAIMS: &[RouteClaim] = &[
    overlapping(Some(Method::POST), PathMatch::Template("/api/mcp/{}/call")),
    overlapping(None, PathMatch::Segment("/api/mcp")),
];

impl RouteFamily<FrontDoorState> for Overlapping {
    fn name(&self) -> &'static str {
        "fixture-overlap"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        OVERLAPPING_CLAIMS
    }

    fn claim_enabled(&self, _state: &FrontDoorState) -> bool {
        true
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async { Err(Response::new(Body::from("overlap"))) })
    }
}

/// Where another family's rows overlap the REST rows, the REST rows win their own paths: an
/// Exact row beats a Template row and a Template row beats a Segment row. The overlapping
/// family keeps every path the REST rows do not claim.
#[test]
fn the_rest_rows_win_their_paths_over_overlapping_template_and_segment_rows() {
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), None, Default::default()).expect("auth state"),
    );
    let state = FrontDoorState::new(
        SocketAddr::from(([127, 0, 0, 1], 9)),
        BackendState::Down,
        auth,
    );
    let mut families = GatewayMount::Native.families(FAMILIES);
    let gateway = RouteTable::new(&families, &BTreeMap::new(), &state)
        .claim_owner(&Method::POST, CALL_PATH, false)
        .expect("the native mount claims the call route");
    families.push(&OVERLAPPING);
    let table = RouteTable::new(&families, &BTreeMap::new(), &state);
    let cases = [
        (Method::POST, CALL_PATH, gateway),
        (Method::GET, "/api/mcp/tools", gateway),
        (Method::POST, "/api/mcp/tools/schema", gateway),
        (Method::GET, "/api/mcp/fixture-server/tools", gateway),
        (
            Method::POST,
            "/api/mcp/fixture-server/tools/fixture-tool",
            gateway,
        ),
        (
            Method::POST,
            "/api/mcp/fixture-server/call",
            "fixture-overlap",
        ),
        (Method::GET, "/api/mcp/elsewhere", "fixture-overlap"),
    ];
    let observed: Vec<Option<&str>> = cases
        .iter()
        .map(|(method, path, _)| table.claim_owner(method, path, false))
        .collect();
    let expected: Vec<Option<&str>> = cases.iter().map(|(_, _, owner)| Some(*owner)).collect();
    assert_eq!(observed, expected);
}

/// Python's own refusals of the caller context, raised through the endpoint, answer
/// verbatim with nothing dispatched and no op frame.
#[test]
fn a_caller_context_refusal_answers_verbatim() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let conflict = json!({"detail": {
            "success": false, "error_code": "SESSION_REQUIRED",
            "error": "Wrapper caller session could not be resolved",
            "terminal_context_seen": false,
        }});
        let forbidden = json!({"detail": "Agent run identity mismatch"});
        fixture.context(Ctx::Status(409, conflict.clone()));
        fixture.context(Ctx::Status(403, forbidden.clone()));
        let first = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})).wrapped())
            .await;
        let second = fixture
            .send(&Req::per_tool(REMOTE, "remote_tool", json!({})).agent())
            .await;
        assert_eq!(
            (first, second),
            (
                Reply {
                    status: 409,
                    body: conflict
                },
                Reply {
                    status: 403,
                    body: forbidden
                }
            )
        );
        assert_eq!(fixture.log.events(), ["context", "context"]);
    });
}

// ---------------------------------------------------------------------------------------
// Native calls.

/// An API-key call with no wrapper marker runs no op and tracks nothing: its scope is the
/// endpoint's context, which the handler is given, and the dispatch writes one
/// `tool_metrics` upsert and one `tool_call` event.
#[test]
fn an_unmarked_api_key_native_call_runs_no_op_and_takes_the_context_scope() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let reply = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({"a": 1})))
            .await;
        assert_eq!(reply, ok(json!({"success": true, "echo": {"a": 1}})));
        assert_eq!(fixture.log.events(), ["context", "native native_tool"]);
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(CALLER_SESSION.to_owned()),
                Some(DISPATCH_PROJECT.to_owned()),
                json!({"a": 1})
            )]
        );
        assert_eq!(
            fixture.log.contexts(),
            [json!({
                "surface": "rest",
                "arguments": {"a": 1},
                "body": {"server_name": NATIVE, "tool_name": "native_tool", "arguments": {"a": 1}},
            })]
        );
    });
    assert_eq!(
        hub.rows(
            "SELECT project_id::text, server_name, tool_name, call_count::text \
             FROM tool_metrics"
        ),
        [vec![
            DISPATCH_PROJECT.to_owned(),
            NATIVE.to_owned(),
            "native_tool".to_owned(),
            "1".to_owned()
        ]]
    );
    assert_eq!(
        hub.rows("SELECT event_type, project_id::text, session_id::text, name FROM metrics_events"),
        [vec![
            "tool_call".to_owned(),
            DISPATCH_PROJECT.to_owned(),
            CALLER_SESSION.to_owned(),
            "native_tool".to_owned()
        ]]
    );
}

/// An unmarked API-key call still offloads a large result, in the context's dispatch
/// project, while the per-tool route's CLI-internal call keeps it inline.
#[test]
fn an_unmarked_call_offloads_and_a_cli_internal_per_tool_call_stays_inline() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let offloaded = fixture
            .send(&Req::call(NATIVE, "large_tool", json!({})))
            .await;
        let inline = fixture
            .send(&Req::per_tool(NATIVE, "large_tool", json!({})).set(CLI_INTERNAL, "1"))
            .await;
        assert_eq!(
            (
                offloaded.status,
                &offloaded.body["success"],
                &offloaded.body["offloaded"]
            ),
            (200, &json!(true), &json!(true)),
            "{offloaded:?}"
        );
        assert_eq!(
            inline,
            ok(json!({"success": true, "text": "x".repeat(LARGE)}))
        );
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
    });
    assert_eq!(
        hub.stored(),
        [vec![
            DISPATCH_PROJECT.to_owned(),
            NATIVE.to_owned(),
            "large_tool".to_owned()
        ]]
    );
}

/// An agent bearer's call runs both phases, and the handler is given the decided scope's
/// session and dispatch project. Each phase's authority is the verified credential's, whole:
/// the before phase carries the call context's, and the after phase carries the completion
/// scope's. The bearer's machine has no owner on the hub, so it has no scope user.
#[test]
fn an_agent_bearer_native_call_runs_both_phases_under_its_own_authority() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.context(Ctx::Session(Some(AGENT_SESSION)));
        let mut decided = allow(NATIVE, "native_tool", json!({"a": 1}), json!({}));
        decided["effective_session_id"] = json!(AGENT_SESSION);
        fixture.decide(decided);
        let reply = fixture
            .send(&Req::per_tool(NATIVE, "native_tool", json!({"a": 1})).agent())
            .await;
        assert_eq!(reply, ok(json!({"success": true, "echo": {"a": 1}})));
        assert_eq!(
            fixture.log.events(),
            ["context", "op before", "native native_tool", "op after"]
        );
        let ops = fixture.log.ops();
        let verified = json!({
            "class": "agent",
            "session_id": AGENT_SESSION,
            "agent_run_id": null,
            "project_id": CALLER_PROJECT,
            "machine_id": AGENT_MACHINE,
            "scope_user_id": null,
        });
        let authorities: Vec<Value> = ops.iter().map(|op| op["authority"].clone()).collect();
        assert_eq!(authorities, [verified.clone(), verified]);
        assert_eq!(
            (
                &ops[1]["effective_session_id"],
                &ops[1]["dispatch_project_id"]
            ),
            (&json!(AGENT_SESSION), &json!(DISPATCH_PROJECT))
        );
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(AGENT_SESSION.to_owned()),
                Some(DISPATCH_PROJECT.to_owned()),
                json!({"a": 1})
            )]
        );
    });
}

/// A native configuration write over REST runs for an API key and for a class A cookie,
/// each through the real front door: both reach the Native handler as the operator, the
/// callers Python's request principal reads as the operator
/// (`src/gobby/servers/auth_service.py:578-595`, ruling B1a).
#[test]
fn a_rest_config_write_runs_for_an_api_key_and_a_class_a_cookie_as_the_operator() {
    // A fixed fixture value with no secret in it.
    let token = "class-a-rest-fixture-".repeat(3);
    let hub = Hub::start();
    hub.class_a_session(&token);
    hub.runtime.block_on(async {
        let fixture = Fixture::configuring(&hub).await;
        let by_key = fixture
            .send(&Req::call(NATIVE, CONFIG_WRITE, json!({})))
            .await;
        let by_cookie = fixture
            .send(
                &Req::call(NATIVE, CONFIG_WRITE, json!({}))
                    .without("authorization")
                    .set("cookie", &format!("gobby_session={token}")),
            )
            .await;
        let written = ok(json!({"success": true, "written": true}));
        assert_eq!((by_key, by_cookie), (written.clone(), written));
        assert_eq!(
            fixture.log.principals(),
            [Some("operator".to_owned()), Some("operator".to_owned())]
        );
    });
}

/// Every other caller keeps no principal on REST. An agent bearer's call reaches the Native
/// handler with none, so the configuration write refuses it. A break-glass caller has no
/// authority and is relayed whole, so no handler runs.
#[test]
fn a_rest_config_write_from_an_agent_or_an_authority_less_caller_has_no_principal() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::configuring(&hub).await;
        fixture.context(Ctx::Session(Some(AGENT_SESSION)));
        let mut decided = allow(NATIVE, CONFIG_WRITE, json!({}), json!({}));
        decided["effective_session_id"] = json!(AGENT_SESSION);
        fixture.decide(decided);
        let by_agent = fixture
            .send(&Req::per_tool(NATIVE, CONFIG_WRITE, json!({})).agent())
            .await;
        assert_eq!(by_agent.body["error"]["code"], "forbidden", "{by_agent:?}");
        assert_eq!(fixture.log.principals(), [None]);

        let break_glass = Req::call(NATIVE, CONFIG_WRITE, json!({}))
            .without("authorization")
            .set("x-gobby-break-glass", BREAK_GLASS);
        let relayed_whole = fixture.send(&break_glass).await;
        assert_eq!(
            relayed_whole,
            relayed(&break_glass.method, &break_glass.target)
        );
        assert_eq!(fixture.log.principals(), [None], "no further dispatch");
    });
}

/// A Proxy REST call is given the configured tool timeout, as Python's route gives it
/// (`_mcp_call_timeout`), and the endpoint client waits that long plus its slack, not the
/// route deadline. Scaled down: a 2 s tool timeout over a 1 s route deadline, with a tool
/// that answers at 1.5 s.
#[test]
fn a_proxy_rest_call_waits_the_configured_tool_timeout_plus_slack() {
    let hub = Hub::start();
    hub.configure("mcp_client_proxy.tool_timeout", &json!(2));
    hub.runtime.block_on(async {
        let fixture =
            Fixture::scaled(&hub, Duration::from_millis(100), Duration::from_secs(1)).await;
        for _ in 0..2 {
            fixture.endpoint(Ep::Late(
                Duration::from_millis(1500),
                json!({"success": true, "late": true}),
            ));
        }
        let per_tool = fixture
            .send(&Req::per_tool(REMOTE, "remote_tool", json!({})))
            .await;
        let call = fixture
            .send(&Req::call(REMOTE, "remote_tool", json!({})))
            .await;
        let late = ok(json!({"success": true, "late": true}));
        assert_eq!((per_tool, call), (late.clone(), late));
        let timeouts: Vec<Value> = fixture
            .log
            .sends()
            .iter()
            .map(|sent| sent["timeout"].clone())
            .collect();
        assert_eq!(timeouts, [json!(2.0), json!(2.0)]);
    });
}

/// A Native call the policy rewrites to a Proxy target carries the configured tool timeout
/// to the endpoint, and the client waits it out as for a call made to the Proxy tool.
/// Scaled as above: a 2 s tool timeout over a 1 s route deadline, answered at 1.5 s.
#[test]
fn a_native_call_rewritten_to_a_proxy_target_carries_the_configured_tool_timeout() {
    let hub = Hub::start();
    hub.configure("mcp_client_proxy.tool_timeout", &json!(2));
    hub.runtime.block_on(async {
        let fixture =
            Fixture::scaled(&hub, Duration::from_millis(100), Duration::from_secs(1)).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        fixture.endpoint(Ep::Late(
            Duration::from_millis(1500),
            json!({"success": true, "late": true}),
        ));
        let reply = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})).wrapped())
            .await;
        assert_eq!(reply, ok(json!({"success": true, "late": true})));
        let timeouts: Vec<Value> = fixture
            .log
            .sends()
            .iter()
            .map(|sent| sent["timeout"].clone())
            .collect();
        assert_eq!(timeouts, [json!(2.0)]);
        assert_eq!(fixture.log.handed(), Vec::<Handed>::new());
    });
}

/// The per-tool route reads `intent` as Starlette parses a query string: `+` is a space and
/// percent escapes decode, in keys and values alike, and the last value stands. The decoded
/// intent reaches the Native handler's context and both completion legs, whose offloaded
/// envelopes carry its matches. A percent-encoded tool segment dispatches as its decoded
/// name.
#[test]
fn a_percent_encoded_intent_is_decoded_and_reaches_the_handler_and_both_completions() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.endpoint(Ep::Echo(
            OTHER_PROJECT,
            json!({"success": true, "text": "y".repeat(LARGE)}),
        ));
        let at = |server: &str, tool: &str, query: &str| {
            Req::post(
                &format!("/api/mcp/{server}/tools/{tool}{query}"),
                &json!({}),
            )
        };
        let native = fixture
            .send(&at(NATIVE, "large_tool", "?intent=read%20only"))
            .await;
        let echoed = fixture
            .send(&at(
                NATIVE,
                "native%5Ftool",
                "?in%74ent=first&intent=read+only",
            ))
            .await;
        let proxied = fixture
            .send(&at(REMOTE, "remote_tool", "?intent=read%20only"))
            .await;
        for envelope in [&native, &proxied] {
            assert_eq!(
                (
                    envelope.status,
                    &envelope.body["offloaded"],
                    envelope.body["matches"].is_array()
                ),
                (200, &json!(true), true),
                "{envelope:?}"
            );
        }
        assert_eq!(echoed, ok(json!({"success": true, "echo": {}})));
        assert_eq!(
            fixture.log.intents(),
            [Some("read only".to_owned()), Some("read only".to_owned())]
        );
        assert_eq!(
            fixture.log.events(),
            [
                "context?intent=read%20only",
                "native large_tool",
                "context?in%74ent=first&intent=read+only",
                "native native_tool",
                "endpoint?intent=read%20only"
            ]
        );
    });
}

/// A session-bound caller's CLI-internal call with no wrapper runs the pass, and both of its
/// phases carry `cli_internal` true, Native and Proxy alike.
#[test]
fn a_session_bound_cli_internal_call_runs_the_pass_as_cli_internal() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        for (server, tool) in [(NATIVE, "native_tool"), (REMOTE, "remote_tool")] {
            fixture.context(Ctx::Session(Some(AGENT_SESSION)));
            let mut decided = ticketed(server, tool, json!({}));
            decided["effective_session_id"] = json!(AGENT_SESSION);
            fixture.decide(decided);
        }
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true})));
        for (server, tool) in [(NATIVE, "native_tool"), (REMOTE, "remote_tool")] {
            let reply = fixture
                .send(
                    &Req::per_tool(server, tool, json!({}))
                        .agent()
                        .set(CLI_INTERNAL, "1"),
                )
                .await;
            assert_eq!(reply.status, 200, "{reply:?}");
        }
        assert_eq!(
            fixture.log.events(),
            [
                "context",
                "op before",
                "native native_tool",
                "op after",
                "context",
                "op before",
                "endpoint",
                "op after"
            ]
        );
        let flags: Vec<(Value, Value)> = fixture
            .log
            .ops()
            .iter()
            .map(|op| (op["phase"].clone(), op["cli_internal"].clone()))
            .collect();
        let phases = [json!("before"), json!("after")];
        assert_eq!(
            flags,
            phases
                .iter()
                .chain(&phases)
                .map(|phase| (phase.clone(), json!(true)))
                .collect::<Vec<_>>()
        );
        assert_eq!(fixture.log.sends()[0]["cli_internal"], json!(true));
    });
}

/// A marked API-key call runs the pass with the API key's own authority, which the after
/// phase carries too.
#[test]
fn a_marked_api_key_call_carries_its_verified_authority_through_both_phases() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.decide(allow(NATIVE, "native_tool", json!({}), json!({})));
        let reply = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})).wrapped())
            .await;
        assert_eq!(reply, ok(json!({"success": true, "echo": {}})));
        let authority = json!({"class": "api_key", "scope_user_id": "user-1"});
        let carried: Vec<Value> = fixture
            .log
            .ops()
            .iter()
            .map(|op| op["authority"].clone())
            .collect();
        assert_eq!(carried, [authority.clone(), authority]);
    });
}

/// A policy denial and an invalid call answer the op's payload in Python's REST failure
/// shape, with no dispatch and no after phase, so the tracker sees neither; the invalid
/// call's schema latches the lease once.
#[test]
fn a_policy_denial_or_an_invalid_call_dispatches_nothing_and_runs_no_after_phase() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let denied = json!({"success": false, "error": "denied by a fixture rule"});
        let invalid = json!({
            "success": false, "error": "bad arguments", "error_code": "INVALID_ARGUMENTS",
            "schema": {"type": "object"},
        });
        fixture.decide(json!({"decision": "deny", "payload": denied}));
        fixture.decide(json!({"decision": "invalid", "payload": invalid}));
        let first = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})).wrapped())
            .await;
        let second = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})).wrapped())
            .await;
        assert_eq!((first, second), (ok(denied), ok(invalid)));
        assert_eq!(fixture.log.phases(), ["before", "before"]);
        assert_eq!(fixture.log.handed(), Vec::<Handed>::new());
        assert_eq!(fixture.log.leases.load(Ordering::SeqCst), 1);
    });
    // A refusal's tracking is the op's: the gateway itself writes no open tool error.
    assert_eq!(hub.open_tool_errors(), Vec::<Vec<String>>::new());
}

/// A decision whose worker generation is replaced as it is delivered authorizes nothing,
/// on a Native tool and on a Proxy tool alike: "policy evaluation unavailable", with no
/// handler call, no endpoint call and no lease write.
#[test]
fn a_generation_replaced_as_the_allow_is_delivered_authorizes_nothing() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let unavailable = ok(json!({"success": false, "error": "policy evaluation unavailable"}));
        fixture.replace_while_deciding();
        fixture.decide(allow(NATIVE, "native_tool", json!({}), json!({})));
        let native = fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})).wrapped())
            .await;
        fixture.replace_while_deciding();
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({})));
        let proxy = fixture
            .send(&Req::call(REMOTE, "remote_tool", json!({})).wrapped())
            .await;
        assert_eq!((native, proxy), (unavailable.clone(), unavailable));
        assert_eq!(
            fixture.log.events(),
            ["context", "op before", "context", "op before"]
        );
        assert_eq!(fixture.log.leases.load(Ordering::SeqCst), 0);
    });
}

/// A schema lookup of a Native tool answers the registry's schema in Python's shape, and
/// records the schema lease only under enforcement. A Proxy tool's lookup relays whole.
#[test]
fn a_native_schema_answers_natively_and_leases_only_under_enforcement() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let body = json!({"server_name": NATIVE, "tool_name": "native_tool"});
        let unmarked = fixture
            .send(&Req::post("/api/mcp/tools/schema", &body))
            .await;
        let marked = fixture
            .send(&Req::post("/api/mcp/tools/schema", &body).wrapped())
            .await;
        let remote = Req::post(
            "/api/mcp/tools/schema",
            &json!({"server_name": REMOTE, "tool_name": "remote_tool"}),
        );
        let relay = fixture.send(&remote).await;
        let schema = ok(json!({
            "success": true,
            "name": "native_tool",
            "inputSchema": {},
            "server": NATIVE,
            "description": "A REST fixture tool",
        }));
        assert_eq!(
            (unmarked, marked, relay),
            (
                schema.clone(),
                schema,
                relayed(&Method::POST, "/api/mcp/tools/schema")
            )
        );
        assert_eq!(fixture.log.leases.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
    });
}

// ---------------------------------------------------------------------------------------
// Proxy calls.

/// An unmarked API-key call to a Proxy tool makes no context request and runs no op: it
/// reaches the endpoint once, undecided, on the REST surface with the route's body, and
/// its scope is the pair the endpoint reports, so a large result is stored in that
/// project.
#[test]
fn an_unmarked_proxy_call_is_sent_undecided_and_takes_the_endpoints_pair() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.endpoint(Ep::Echo(
            OTHER_PROJECT,
            json!({"success": true, "text": "y".repeat(LARGE)}),
        ));
        let reply = fixture
            .send(&Req::per_tool(REMOTE, "remote_tool", json!({"q": 1})))
            .await;
        assert_eq!(
            (
                reply.status,
                &reply.body["success"],
                &reply.body["offloaded"]
            ),
            (200, &json!(true), &json!(true)),
            "{reply:?}"
        );
        assert_eq!(fixture.log.events(), ["endpoint"]);
        assert_eq!(
            fixture.log.sends(),
            [json!({
                "surface": "rest",
                "server_name": REMOTE,
                "tool_name": "remote_tool",
                "arguments": {"q": 1},
                "body": {"q": 1},
                "timeout": DEFAULT_TOOL_TIMEOUT,
                "cli_internal": false,
            })]
        );
    });
    assert_eq!(
        hub.stored(),
        [vec![
            OTHER_PROJECT.to_owned(),
            REMOTE.to_owned(),
            "remote_tool".to_owned()
        ]]
    );
}

/// A marked call to a Proxy tool takes one context request and one resolving op, then
/// reaches the endpoint once with the decided pair and the ticket, and the after phase runs.
#[test]
fn a_marked_proxy_call_sends_the_decided_pair_and_its_ticket() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.decide(ticketed(REMOTE, "remote_tool", json!({"q": 1})));
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true, "n": 1})));
        let reply = fixture
            .send(&Req::call(REMOTE, "remote_tool", json!({"q": 1})).wrapped())
            .await;
        assert_eq!(reply, ok(json!({"success": true, "n": 1})));
        assert_eq!(
            fixture.log.events(),
            ["context", "op before", "endpoint", "op after"]
        );
        assert_eq!(fixture.log.ops()[0]["resolve"], json!(true));
        let sent = &fixture.log.sends()[0];
        assert_eq!(
            (
                &sent["surface"],
                &sent["decided"],
                &sent["prepared"],
                &sent["body"]
            ),
            (
                &json!("rest"),
                &json!({"session_id": CALLER_SESSION, "project_id": CALLER_PROJECT}),
                &json!({"ticket": TICKET}),
                &json!({"server_name": REMOTE, "tool_name": "remote_tool", "arguments": {"q": 1}}),
            )
        );
    });
}

/// A per-tool CLI-internal call to a Proxy tool tells the endpoint so.
#[test]
fn a_cli_internal_per_tool_proxy_call_is_sent_as_cli_internal() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true})));
        let reply = fixture
            .send(&Req::per_tool(REMOTE, "remote_tool", json!({})).set(CLI_INTERNAL, "1"))
            .await;
        assert_eq!(reply, ok(json!({"success": true})));
        assert_eq!(fixture.log.sends()[0]["cli_internal"], json!(true));
    });
}

/// Python's REST failure shapes: a failed MCP tool result is wrapped with its error
/// snippet and the result, null fields kept as Python's route serializes the model, and a
/// failed dict answers itself with `success: false`.
#[test]
fn failed_results_answer_pythons_rest_failure_shapes() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let tool_result = json!({
            "_meta": null,
            "content": [{"type": "text", "text": "it broke"}],
            "structuredContent": null,
            "isError": true,
        });
        fixture.endpoint(Ep::Tool(tool_result.clone()));
        let wrapped = fixture
            .send(&Req::per_tool(REMOTE, "remote_tool", json!({})))
            .await;
        let flat = fixture
            .send(&Req::call(NATIVE, "failing_tool", json!({})))
            .await;
        let snippet = extract_error_snippet(&Json::from(&tool_result));
        assert_eq!(
            (wrapped, flat),
            (
                ok(json!({"error": snippet, "result": tool_result, "success": false})),
                ok(json!({"success": false, "error": "fixture failure", "code": 7})),
            )
        );
    });
    // An unmarked failure is tracked by no one: the gateway writes no open tool error.
    assert_eq!(hub.open_tool_errors(), Vec::<Vec<String>>::new());
}

/// The calls' moves of the three counters while `run` runs.
async fn moved<F: std::future::Future<Output = R>, R>(run: F) -> (R, Vec<u64>) {
    let start = counters();
    let result = run.await;
    let moved = counters().iter().zip(start).map(|(e, s)| e - s).collect();
    (result, moved)
}

/// The endpoint's answer that it dispatched nothing: `result` as Python's call gave it.
fn undispatched(server: &str, tool: &str, result: Value) -> Ep {
    Ep::Raw(
        200,
        json!({
            "compat": 1, "dispatched": false, "outcome_class": "invalid_call",
            "server_name": server, "tool_name": tool, "arguments": {},
            "effective_session_id": null, "project_id": DISPATCH_PROJECT,
            "result_type": "dict", "result": result,
        }),
    )
}

/// Python's call route answers an unexpected error 500 "Internal server error", counting
/// the call as failed (`execution.py:695`, `:705`): so does an endpoint failure on REST.
#[test]
fn an_unexpected_endpoint_failure_answers_500_internal_server_error() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.endpoint(Ep::Raw(500, json!({"error": "internal error"})));
        fixture.endpoint(Ep::Raw(502, json!({"error": "bad gateway"})));
        let (replies, counted) = moved(async {
            (
                fixture
                    .send(&Req::call(REMOTE, "remote_tool", json!({})))
                    .await,
                fixture
                    .send(&Req::per_tool(REMOTE, "remote_tool", json!({})))
                    .await,
            )
        })
        .await;
        let internal = Reply {
            status: 500,
            body: json!({"detail": "Internal server error"}),
        };
        assert_eq!(replies, (internal.clone(), internal));
        assert_eq!(counted, [2, 0, 2]);
    });
}

/// The caller context Python derives for a call, carrying its server checks: the call
/// route's at the caller's scope, resolved to `route` or unknown for `None`, and the
/// service's at the dispatch project, `unresolved` when it misses.
fn checked(route: Option<&str>, unresolved: Value) -> Ctx {
    Ctx::Raw(
        Duration::ZERO,
        200,
        json!({
            "compat": 1, "session_id": CALLER_SESSION, "project_id": CALLER_PROJECT,
            "dispatch_project_id": DISPATCH_PROJECT,
            "server_resolution": {"route": route, "unresolved": unresolved},
        }),
    )
}

/// Python's call route checks the caller's server before anything else runs
/// (`execution.py:628-650`), and its service checks it again at the dispatch project before
/// any enforcement (`tool_execution.py:421-432`). The gateway answers both from the context
/// reply's checks, with the inbound query carried to the endpoint, before any op phase or
/// dispatch, marked or not:
/// - a server the route's scope does not resolve answers Python's 200 "Unknown MCP server"
///   body, moving only the total;
/// - a server the dispatch project does not resolve answers the service's undispatched
///   `SERVER_NOT_FOUND` as the route shapes a failure, counted as failed.
///
/// A resolved name is the one dispatched. Native registry servers are the gateway's own, and
/// the per-tool route has no such check (`execution.py:747-771`).
#[test]
fn the_call_route_answers_pythons_server_checks_before_any_pass() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let missing = "fixture-rest-missing";
        let scoped = json!({
            "success": false,
            "error": format!("Server '{missing}' not found in project scope {DISPATCH_PROJECT}"),
            "error_code": "SERVER_NOT_FOUND", "server_name": missing, "tool_name": "probe",
        });
        let global = |server: &str| {
            Req::post(
                &format!("{CALL_PATH}?scope=global"),
                &json!({"server_name": server, "tool_name": "probe", "arguments": {}}),
            )
        };
        for _ in 0..2 {
            fixture.context(checked(None, Value::Null));
        }
        for _ in 0..2 {
            fixture.context(checked(Some(missing), scoped.clone()));
        }
        let (refused, counted) = moved(async {
            let mut replies = Vec::new();
            for request in [
                global(missing),
                global(missing).wrapped(),
                Req::call(missing, "probe", json!({})),
                Req::call(missing, "probe", json!({})).wrapped(),
            ] {
                replies.push(fixture.send(&request).await);
            }
            replies
        })
        .await;
        let unknown =
            ok(json!({"success": false, "error": format!("Unknown MCP server: '{missing}'")}));
        assert_eq!(
            refused,
            [unknown.clone(), unknown, ok(scoped.clone()), ok(scoped)]
        );
        assert_eq!(counted, [4, 0, 2]);
        assert_eq!(
            fixture.log.events(),
            [
                "context?scope=global",
                "context?scope=global",
                "context",
                "context"
            ]
        );
        fixture.context(checked(Some(REMOTE), Value::Null));
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true})));
        fixture.context(checked(None, Value::Null));
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true})));
        let passed = [
            Req::post(
                &format!("{CALL_PATH}?scope=global"),
                &json!({
                    "server_name": "FIXTURE-REST-REMOTE", "tool_name": "remote_tool",
                    "arguments": {},
                }),
            ),
            Req::call(NATIVE, "native_tool", json!({})),
            Req::per_tool(REMOTE, "remote_tool", json!({})),
        ];
        let mut replies = Vec::new();
        for request in &passed {
            replies.push(fixture.send(request).await);
        }
        let done = ok(json!({"success": true}));
        assert_eq!(
            replies,
            [done.clone(), ok(json!({"success": true, "echo": {}})), done]
        );
        let sent: Vec<Value> = fixture
            .log
            .sends()
            .iter()
            .map(|send| send["server_name"].clone())
            .collect();
        assert_eq!(sent, [json!(REMOTE), json!(REMOTE)]);
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
        assert_eq!(
            fixture.log.events()[4..],
            [
                "context?scope=global",
                "endpoint?scope=global",
                "context",
                "native native_tool",
                "endpoint"
            ]
        );
    });
}

/// A null or empty `server_id` names no server: the call route answers the same server
/// checks for the name, marked or unmarked, before any pass.
#[test]
fn a_null_or_empty_server_id_takes_the_name_s_server_checks() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let missing = "fixture-rest-missing";
        let scoped = json!({
            "success": false,
            "error": format!("Server '{missing}' not found in project scope {DISPATCH_PROJECT}"),
            "error_code": "SERVER_NOT_FOUND", "server_name": missing, "tool_name": "probe",
        });
        let named = |id: Value| {
            let body = json!({
                "server_name": missing, "tool_name": "probe", "arguments": {}, "server_id": id,
            });
            Req::post(CALL_PATH, &body)
        };
        let mut requests = Vec::new();
        for id in [Value::Null, json!("")] {
            for unresolved in [Value::Null, scoped.clone()] {
                let route = (!unresolved.is_null()).then_some(missing);
                for wrapped in [false, true] {
                    fixture.context(checked(route, unresolved.clone()));
                    let request = named(id.clone());
                    requests.push(if wrapped { request.wrapped() } else { request });
                }
            }
        }
        let (replies, counted) = moved(async {
            let mut replies = Vec::new();
            for request in &requests {
                replies.push(fixture.send(request).await);
            }
            replies
        })
        .await;
        let unknown =
            ok(json!({"success": false, "error": format!("Unknown MCP server: '{missing}'")}));
        let one = [unknown.clone(), unknown, ok(scoped.clone()), ok(scoped)];
        assert_eq!(replies, [one.clone(), one].concat());
        assert_eq!(counted, [8, 0, 4]);
        assert_eq!(fixture.log.events(), vec!["context"; 8]);
    });
}

/// An unmarked call whose name the call route resolves to a Native entry is a Native call:
/// its handler is given the context's session and dispatch project.
#[test]
fn an_unmarked_call_resolved_to_a_native_entry_takes_the_context_pair() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.context(checked(Some(NATIVE), Value::Null));
        let upper = NATIVE.to_uppercase();
        let reply = fixture
            .send(&Req::call(&upper, "native_tool", json!({"a": 1})))
            .await;
        assert_eq!(reply, ok(json!({"success": true, "echo": {"a": 1}})));
        assert_eq!(fixture.log.events(), ["context", "native native_tool"]);
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(CALLER_SESSION.to_owned()),
                Some(DISPATCH_PROJECT.to_owned()),
                json!({"a": 1})
            )]
        );
    });
}

/// Every `SERVER_NOT_FOUND` the endpoint or the op answers is the failed result it is,
/// counted as failed:
/// - the per-tool route has no route check (`execution.py:747-771`);
/// - a decision rewritten to a server that does not resolve names that server;
/// - a dispatched tool may answer the same code itself.
#[test]
fn a_server_not_found_answer_stays_a_failed_result() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let missing = "fixture-rest-missing";
        let not_found = |server: &str, error: String| {
            json!({
                "success": false, "error": error, "error_code": "SERVER_NOT_FOUND",
                "server_name": server, "tool_name": "probe",
            })
        };
        let scoped = not_found(
            missing,
            format!("Server '{missing}' not found in project scope {CALLER_PROJECT}"),
        );
        let namespace = not_found(
            NAMESPACE,
            "Tool 'probe' not found on any server (server_name='gobby' is not a real server \
             — use list_mcp_servers() to discover server names)"
                .into(),
        );
        let mut unresolved = allow(missing, "probe", json!({}), json!({}));
        unresolved["unresolved"] = scoped.clone();
        fixture.endpoint(undispatched(NAMESPACE, "probe", namespace.clone()));
        fixture.decide(unresolved);
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, scoped.clone()));
        let (replies, counted) = moved(async {
            let mut replies = Vec::new();
            for request in [
                Req::per_tool(NAMESPACE, "probe", json!({})),
                Req::call(REMOTE, "remote_tool", json!({})).wrapped(),
                Req::call(REMOTE, "remote_tool", json!({})),
            ] {
                replies.push(fixture.send(&request).await);
            }
            replies
        })
        .await;
        assert_eq!(replies, [ok(namespace), ok(scoped.clone()), ok(scoped)]);
        assert_eq!(counted, [3, 0, 3]);
        assert_eq!(
            fixture.log.events(),
            ["endpoint", "context", "op before", "context", "endpoint"]
        );
    });
}

/// The three call counters move as Python's route moves them: every call the gateway
/// answers counts once in the total, a success or a failure once more, and a route
/// refusal in the total only. A relayed call counts nothing here, since Python counts it.
#[test]
fn the_call_counters_move_as_pythons_route_moves_them() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let start = counters();
        fixture
            .send(&Req::call(NATIVE, "native_tool", json!({})))
            .await;
        fixture
            .send(&Req::per_tool(NATIVE, "failing_tool", json!({})))
            .await;
        fixture
            .send(&Req::post(
                "/api/mcp/tools/call",
                &json!({"server_name": NATIVE}),
            ))
            .await;
        fixture
            .send(&Req::new(Method::POST, "/api/mcp/tools/call").raw(b"{not json"))
            .await;
        let end = counters();
        let moved: Vec<u64> = end
            .iter()
            .zip(start)
            .map(|(end, start)| end - start)
            .collect();
        assert_eq!(moved, [3, 1, 1]);
    });
}

// ---------------------------------------------------------------------------------------
// The outbound bound.

/// The guidance of a request over the outbound bound.
const REQUEST_TOO_LARGE: &str = "The request is over the 16 MiB bound on a tool call sent to \
     the backend. Nothing was sent and the tool did not run. Send a smaller request.";

/// The keys of gcore's envelope for a result over the storage cap, in its order.
fn too_large_keys() -> Vec<String> {
    let serialized = Serialized {
        text: "x".into(),
        content_kind: "json",
        payload: Json::Null,
    };
    let envelope = too_large_envelope(&OffloadConfig::default(), "s", "t", &serialized, 1);
    let envelope: Value =
        serde_json::from_str(&dumps(&envelope, COMPACT).expect("it encodes")).expect("it parses");
    envelope
        .as_object()
        .expect("an object")
        .keys()
        .cloned()
        .collect()
}

/// The answer to a call to `server:tool` whose request is `request`, over the bound: gcore's
/// keys, with the request's length in characters.
fn request_too_large(server: &str, tool: &str, request: &CallReq) -> Reply {
    let text = serde_json::to_string(request).expect("the request encodes");
    let body = json!({
        "offloaded": false,
        "stored": false,
        "reason": "too_large",
        "server_name": server,
        "tool_name": tool,
        "content_kind": "json",
        "total_chars": text.chars().count(),
        "stored_chars": 0,
        "retrieval_available": false,
        "guidance": REQUEST_TOO_LARGE,
    });
    let keys: Vec<String> = body
        .as_object()
        .expect("an object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, too_large_keys(), "the envelope keys are gcore's");
    ok(body)
}

/// The undecided request a REST call route sends for `body`.
fn undecided(server: &str, tool: &str, arguments: &Value, body: &Value) -> CallReq {
    CallReq {
        surface: "rest".into(),
        server_name: server.into(),
        tool_name: tool.into(),
        arguments: arguments.clone(),
        body: Some(body.clone()),
        session_id: None,
        project_id: None,
        decided: None,
        prepared: None,
        timeout: Some(DEFAULT_TOOL_TIMEOUT),
        cli_internal: false,
    }
}

/// The bytes of `request` encoded.
fn encoded_len(request: &CallReq) -> usize {
    serde_json::to_vec(request)
        .expect("the request encodes")
        .len()
}

/// A call-route body to the Proxy tool whose undecided request is exactly `target` bytes:
/// its arguments carry `blob`, and a key only the body carries pads it byte by byte.
fn sized_body(blob: &str, target: usize) -> (Value, Value) {
    let arguments = json!({"blob": blob});
    let mut body = json!({
        "server_name": REMOTE, "tool_name": "remote_tool", "arguments": arguments, "pad": "",
    });
    let short = encoded_len(&undecided(REMOTE, "remote_tool", &arguments, &body));
    body["pad"] = json!("p".repeat(target - short));
    (arguments, body)
}

/// A call whose request to the endpoint would exceed 16 MiB, though its own body is within
/// the inbound bound, answers gcore's too-large keys worded for a request, counting the
/// request in characters, with no context request, no op frame and nothing sent.
#[test]
fn an_oversized_rest_call_answers_too_large_with_nothing_sent() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let arguments = json!({"blob": "é".repeat(5 * MIB)});
        let body =
            json!({"server_name": REMOTE, "tool_name": "remote_tool", "arguments": arguments});
        let request = Req::post("/api/mcp/tools/call", &body).wrapped();
        let start = counters();
        let reply = fixture.send(&request).await;
        let moved: Vec<u64> = counters().iter().zip(start).map(|(e, s)| e - s).collect();
        let outbound = undecided(REMOTE, "remote_tool", &arguments, &body);
        assert!(encoded_len(&outbound) > 16 * MIB);
        assert_eq!(reply, request_too_large(REMOTE, "remote_tool", &outbound));
        assert_eq!(moved, [1, 0, 1]);
        assert_eq!(fixture.log.events(), Vec::<String>::new());
    });
}

/// The outbound bound is exact: a request of exactly 16 MiB is sent, and one byte more
/// answers too-large with nothing sent.
#[test]
fn the_outbound_bound_admits_exactly_16_mib() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let blob = "z".repeat(4 * MIB);
        let (_, at) = sized_body(&blob, 16 * MIB);
        let (over_arguments, over) = sized_body(&blob, 16 * MIB + 1);
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true})));
        let sent = fixture.send(&Req::post("/api/mcp/tools/call", &at)).await;
        let refused = fixture.send(&Req::post("/api/mcp/tools/call", &over)).await;
        // A marked call 1 KiB under the bound still fits once its decision is added.
        let (marked_arguments, marked) = sized_body(&blob, 16 * MIB - 1024);
        fixture.decide(ticketed(REMOTE, "remote_tool", marked_arguments));
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true})));
        let decided = fixture
            .send(&Req::post("/api/mcp/tools/call", &marked).wrapped())
            .await;
        let outbound = undecided(REMOTE, "remote_tool", &over_arguments, &over);
        assert_eq!(
            (sent, refused, decided),
            (
                ok(json!({"success": true})),
                request_too_large(REMOTE, "remote_tool", &outbound),
                ok(json!({"success": true})),
            )
        );
        // The unmarked call asks for the context for Python's server checks alone.
        assert_eq!(
            fixture.log.events(),
            [
                "context",
                "endpoint",
                "context",
                "op before",
                "endpoint",
                "op after"
            ]
        );
    });
}

/// A call within the bound whose decision rewrites its arguments past it answers the same
/// too-large envelope after the before op, with nothing sent and no after op.
#[test]
fn a_decision_that_grows_the_request_past_the_bound_answers_too_large_after_the_op() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let small = json!({"blob": "z".repeat(4 * MIB)});
        let grown = json!({"blob": "z".repeat(12 * MIB + MIB / 2)});
        fixture.decide(ticketed(REMOTE, "remote_tool", grown.clone()));
        let reply = fixture
            .send(&Req::per_tool(REMOTE, "remote_tool", small.clone()).wrapped())
            .await;
        let outbound = CallReq {
            decided: Some(DecidedPair {
                session_id: Some(CALLER_SESSION.into()),
                project_id: Some(CALLER_PROJECT.into()),
            }),
            prepared: Some(PreparedTicket {
                ticket: TICKET.into(),
            }),
            ..undecided(REMOTE, "remote_tool", &grown, &small)
        };
        assert!(encoded_len(&outbound) > 16 * MIB);
        assert_eq!(reply, request_too_large(REMOTE, "remote_tool", &outbound));
        assert_eq!(fixture.log.events(), ["context", "op before"]);
    });
}
