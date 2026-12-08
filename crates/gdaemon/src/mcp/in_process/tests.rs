//! Verified in-process dispatch over a real `NativeTools` table of synthetic families, with a
//! loopback worker standing in for the Proxy leg. Every test fails first on its positive
//! assertion; the refusal controls that already hold stay green.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use gobby_core::admission::{
    Admission, AgentClaims, Caller, Confinement, DispatchAuthority, InProcessDispatch,
    InProcessDispatchError, LauncherScope,
};
use gobby_core::mcp::{
    ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::{BoundDispatch, NativeDispatch, bind_daemon_owned, bind_verified_dispatch};
use crate::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use crate::front_door::auth::{AuthState, KeyIdentity};
use crate::front_door::health::BackendState;
use crate::front_door::internal_call::{InternalCaller, VerifiedCredential};
use crate::front_door::registry::FAMILIES;
use crate::front_door::routes::RouteTable;
use crate::front_door::{FrontDoor, FrontDoorState};
use crate::mcp::authority::{AuthorizedScope, DaemonOwnedAuthority, EffectAuthority};
use crate::mcp::compat_client::CompatClient;
use crate::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PostDispatch, PreDispatch,
};
use crate::mcp::intercept::{CallerSessions, NativeTools};
use crate::mcp::proxy_backend::ProxyBackend;
use crate::mcp::routing::{Backend, BackendTable, ToolKey};
use crate::mcp::surface::GatewayMount;

const OUTER: &str = "fixture-outer";
const INNER: &str = "fixture-inner";
const REMOTE: &str = "fixture-remote";
const SESSION: &str = "5e000000-0000-4000-8000-0000000000a1";
const OTHER_SESSION: &str = "5e000000-0000-4000-8000-0000000000a2";
const PROJECT: &str = "5e000000-0000-4000-8000-0000000000b1";
const USER: &str = "fixture-user";
/// Not a UUID, so the machine-owner lookup answers no owner without a checkout.
const MACHINE: &str = "fixture-machine";
const COOKIE_A: &str = "fixture-cookie-a";
const COOKIE_B: &str = "fixture-cookie-b";
const BEARER: &str = "Bearer fixture-bearer";
/// Larger than any reply a wrapper would inline, so a truncated or offloaded result shows.
const WHOLE_BYTES: usize = 256 * 1024;
/// The compatibility endpoint's reply: its envelope around the tool result `remote_result`.
const REMOTE_REPLY: &str = r#"{"compat":1,"dispatched":true,"outcome_class":"executed","result_type":"dict","result":{"remote":"whole","items":[1,2,3]},"server_name":"fixture-remote","tool_name":"remote","arguments":{},"effective_session_id":"5e000000-0000-4000-8000-0000000000a1","project_id":"5e000000-0000-4000-8000-0000000000b1"}"#;

/// The tool result inside `REMOTE_REPLY`.
fn remote_result() -> Value {
    json!({"remote": "whole", "items": [1, 2, 3]})
}

/// What the inner family's handler saw on one call.
#[derive(Clone, Debug)]
struct Seen {
    tool: &'static str,
    caller: Option<ToolCaller>,
    session_id: Option<String>,
    project_id: Option<String>,
    principal: Option<String>,
    agent_run_id: Option<String>,
    carried: bool,
    args: Value,
}

type SeenLog = Arc<Mutex<Vec<Seen>>>;

fn seen(log: &SeenLog) -> Vec<Seen> {
    log.lock().expect("seen log").clone()
}

fn record(log: &SeenLog, tool: &'static str, ctx: &ToolContext, args: Value) {
    log.lock().expect("seen log").push(Seen {
        tool,
        caller: ctx.caller.clone(),
        session_id: ctx.session_id.clone(),
        project_id: ctx.project_id.clone(),
        principal: ctx.principal.clone(),
        agent_run_id: ctx.agent_run_id.clone(),
        carried: ctx.dispatch_authority.is_some(),
        args,
    });
}

#[derive(Deserialize, JsonSchema)]
struct RecordArgs {
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ScopedArgs {
    session_id: String,
    project_id: String,
    #[serde(default)]
    user_id: Option<String>,
}

/// The dispatcher slot a family reads at call time, filled after the table is built, as the
/// daemon's services bag is.
#[derive(Clone, Default)]
struct ScriptedDispatchBag(Arc<OnceLock<Arc<dyn InProcessDispatch>>>);

impl ScriptedDispatchBag {
    fn get(&self) -> Option<Arc<dyn InProcessDispatch>> {
        self.0.get().cloned()
    }
}

/// The calling family: `relay` calls the inner family's `record` through the bag with the
/// carrier it received, and answers the nested result whole.
struct OuterFamily(ScriptedDispatchBag);

impl ToolFamily for OuterFamily {
    fn server(&self) -> ToolServer {
        let bag = self.0.clone();
        let relay = ToolDefinition::new(
            "relay",
            "Relays to the inner family",
            move |ctx: ToolContext, args: RecordArgs| {
                let bag = bag.clone();
                async move {
                    let Some(dispatcher) = bag.get() else {
                        return Ok::<Value, ToolError>(json!({"nested_error": "no dispatcher"}));
                    };
                    let authority = ctx.dispatch_authority.clone().unwrap_or_default();
                    let mut nested = Map::new();
                    if let Some(note) = args.note {
                        nested.insert("note".into(), Value::String(note));
                    }
                    Ok(
                        match dispatcher.call(INNER, "record", nested, &authority).await {
                            Ok(result) => json!({"nested": result}),
                            Err(error) => json!({"nested_error": format!("{error:?}")}),
                        },
                    )
                }
            },
        );
        ToolServer::new(OUTER, "Fixture calling family", vec![relay])
    }
}

/// The called family: `record` answers a whole large result, `scoped` requires the
/// context fields the dispatcher may inject.
struct InnerFamily(SeenLog);

impl ToolFamily for InnerFamily {
    fn server(&self) -> ToolServer {
        let log = Arc::clone(&self.0);
        let record_tool = ToolDefinition::new(
            "record",
            "Records its context",
            move |ctx: ToolContext, args: RecordArgs| {
                let log = Arc::clone(&log);
                async move {
                    record(&log, "record", &ctx, json!({"note": args.note}));
                    Ok::<Value, ToolError>(json!({"whole": "x".repeat(WHOLE_BYTES)}))
                }
            },
        );
        let log = Arc::clone(&self.0);
        let scoped = ToolDefinition::new(
            "scoped",
            "Requires session and project",
            move |ctx: ToolContext, args: ScopedArgs| {
                let log = Arc::clone(&log);
                async move {
                    let echoed = json!({
                        "session_id": args.session_id,
                        "project_id": args.project_id,
                        "user_id": args.user_id,
                    });
                    record(&log, "scoped", &ctx, echoed.clone());
                    Ok::<Value, ToolError>(echoed)
                }
            },
        );
        ToolServer::new(INNER, "Fixture called family", vec![record_tool, scoped])
    }
}

/// The proxied family: registered so the table knows the tool, served by the worker.
struct RemoteFamily(SeenLog);

impl ToolFamily for RemoteFamily {
    fn server(&self) -> ToolServer {
        let log = Arc::clone(&self.0);
        let remote = ToolDefinition::new(
            "remote",
            "Served by the worker",
            move |ctx: ToolContext, args: RecordArgs| {
                let log = Arc::clone(&log);
                async move {
                    record(&log, "remote-native", &ctx, json!({"note": args.note}));
                    Ok::<Value, ToolError>(Value::Null)
                }
            },
        );
        let log = Arc::clone(&self.0);
        let scoped = ToolDefinition::new(
            "scoped",
            "Served by the worker; requires session and project",
            move |ctx: ToolContext, args: ScopedArgs| {
                let log = Arc::clone(&log);
                async move {
                    record(
                        &log,
                        "remote-native",
                        &ctx,
                        json!({"session_id": args.session_id}),
                    );
                    Ok::<Value, ToolError>(Value::Null)
                }
            },
        );
        ToolServer::new(REMOTE, "Fixture proxied family", vec![remote, scoped])
    }
}

/// A rule or callback pass that counts its runs and allows everything.
#[derive(Default)]
struct Counting(AtomicUsize);

impl Counting {
    fn runs(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl PreDispatch for Counting {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

impl PostDispatch for Counting {
    fn after<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
        _result: &'a Value,
    ) -> BoxFut<'a, ()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// Session resolution the dispatcher must never consult: context comes from the receipt.
#[derive(Default)]
struct CountingSessions(AtomicUsize);

impl CallerSessions for CountingSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { None })
    }
}

/// One request the loopback worker received.
#[derive(Clone, Debug)]
struct Received {
    body: Value,
}

type Inbox = Arc<Mutex<Vec<Received>>>;

/// A loopback stand-in for the compatibility worker. It records each request and either
/// answers it whole or, when `reply` is `None`, closes after reading it, so the call may
/// have run and its answer is lost.
async fn worker(reply: Option<&'static str>) -> (SocketAddr, Inbox) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("worker listener");
    let address = listener.local_addr().expect("worker address");
    let inbox: Inbox = Arc::default();
    let record = Arc::clone(&inbox);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream, Arc::clone(&record), reply));
        }
    });
    (address, inbox)
}

async fn answer(mut stream: TcpStream, inbox: Inbox, reply: Option<&'static str>) {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    let (head_end, length) = loop {
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (end + 4, length);
        }
    };
    while buffer.len() < head_end + length {
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    inbox.lock().expect("worker inbox").push(Received {
        body: serde_json::from_slice(&buffer[head_end..head_end + length]).unwrap_or(Value::Null),
    });
    if let Some(reply) = reply {
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
    }
}

fn received(inbox: &Inbox) -> Vec<Received> {
    inbox.lock().expect("worker inbox").clone()
}

/// A loopback address nothing listens on.
async fn closed_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("probe listener");
    listener.local_addr().expect("probe address")
}

fn auth() -> Arc<AuthState> {
    Arc::new(AuthState::new("fixture-secret".into(), None, Default::default()).expect("auth"))
}

fn door_state(worker: SocketAddr) -> FrontDoorState {
    FrontDoorState::new(worker, BackendState::Down, auth())
}

/// A pool whose every checkout fails: nothing listens on port 9.
fn failing_pool() -> Pool {
    Pool::build(
        "postgresql://gobby_daemon_runtime@127.0.0.1:9/gobby",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-in-process-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("a lazy pool builds without connecting")
}

/// The real table over the three synthetic families, the worker as its Proxy leg, and the
/// dispatcher filled into the bag.
struct Fixture {
    tools: Option<Arc<NativeTools>>,
    dispatcher: Arc<dyn InProcessDispatch>,
    seen: SeenLog,
    policy: Arc<Counting>,
    post: Arc<Counting>,
    sessions: Arc<CountingSessions>,
    inbox: Inbox,
    db: Pool,
}

impl Fixture {
    async fn new() -> Self {
        let (address, inbox) = worker(Some(REMOTE_REPLY)).await;
        Self::over(address, inbox).await
    }

    async fn over(address: SocketAddr, inbox: Inbox) -> Self {
        let seen: SeenLog = Arc::default();
        let bag = ScriptedDispatchBag::default();
        let registry = ToolRegistry::new(vec![
            Box::new(OuterFamily(bag.clone())),
            Box::new(InnerFamily(Arc::clone(&seen))),
            Box::new(RemoteFamily(Arc::clone(&seen))),
        ])
        .expect("fixture registry");
        let entries = [
            (ToolKey::new(OUTER, "relay"), Backend::Native),
            (ToolKey::new(INNER, "record"), Backend::Native),
            (ToolKey::new(INNER, "scoped"), Backend::Native),
            (ToolKey::new(REMOTE, "remote"), Backend::Proxy),
            (ToolKey::new(REMOTE, "scoped"), Backend::Proxy),
        ];
        let policy = Arc::new(Counting::default());
        let post = Arc::new(Counting::default());
        let sessions = Arc::new(CountingSessions::default());
        let table = BackendTable::new(entries, Some(Arc::clone(&policy) as Arc<dyn PreDispatch>))
            .expect("fixture table");
        let client = CompatClient::new(InternalCaller::new(door_state(address)), 1024 * 1024, 2);
        let proxy = Arc::new(ProxyBackend::new(
            Arc::clone(&policy) as Arc<dyn PreDispatch>,
            client,
        ));
        let tools = Arc::new(
            NativeTools::new(
                registry,
                table,
                Arc::clone(&sessions) as Arc<dyn CallerSessions>,
            )
            .with_post_dispatch(Arc::clone(&post) as Arc<dyn PostDispatch>)
            .with_proxy(proxy),
        );
        let dispatcher: Arc<dyn InProcessDispatch> =
            Arc::new(NativeDispatch::new(Arc::downgrade(&tools)));
        assert!(
            bag.0.set(Arc::clone(&dispatcher)).is_ok(),
            "the bag fills once"
        );
        Self {
            tools: Some(tools),
            dispatcher,
            seen,
            policy,
            post,
            sessions,
            inbox,
            db: failing_pool(),
        }
    }

    async fn call(
        &self,
        server: &str,
        tool: &str,
        args: Value,
        authority: &DispatchAuthority,
    ) -> Result<Value, InProcessDispatchError> {
        let Value::Object(args) = args else {
            panic!("fixture arguments are an object")
        };
        self.dispatcher.call(server, tool, args, authority).await
    }

    /// No policy, callback or session pass ran.
    fn assert_bypassed(&self, case: &str) {
        assert_eq!(self.policy.runs(), 0, "{case}: the rule pass must not run");
        assert_eq!(
            self.post.runs(),
            0,
            "{case}: the after callback must not run"
        );
        assert_eq!(
            self.sessions.0.load(Ordering::SeqCst),
            0,
            "{case}: no session lookup"
        );
    }
}

fn session_claims(kind: &str, run: Option<&str>) -> AgentClaims {
    AgentClaims {
        kind: kind.into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: run.map(str::to_owned),
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    }
}

fn confinement() -> Confinement {
    Confinement {
        user_id: USER.into(),
        project_id: PROJECT.into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    }
}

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
        Caller::Browser { .. } => Some(VerifiedCredential::BrowserCookie(COOKIE_A.into())),
        Caller::BrowserConfined(_) => {
            Some(VerifiedCredential::BrowserConfinedCookie(COOKIE_B.into()))
        }
        Caller::Agent(claims) => Some(VerifiedCredential::Bearer {
            authorization: HeaderValue::from_static(BEARER),
            bound: {
                let mut bound = HeaderMap::new();
                bound.insert(
                    "x-gobby-session-id",
                    HeaderValue::from_str(&claims.session_id).expect("session header"),
                );
                bound
            },
        }),
        Caller::BreakGlass
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. }
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_) => None,
    }
}

/// Verified POST request parts for `caller`.
fn admitted(caller: &Caller) -> Parts {
    admitted_with(Method::POST, caller)
}

fn admitted_with(method: Method, caller: &Caller) -> Parts {
    let mut parts = Request::new(()).into_parts().0;
    parts.method = method;
    parts.extensions.insert(Admission::Admitted(caller.clone()));
    if let Some(credential) = credential(caller) {
        parts.extensions.insert(credential);
    }
    parts
}

fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: USER.into(),
        machine_id: MACHINE.into(),
        key_id: "fixture-key".into(),
    }
}

fn browser() -> Caller {
    Caller::Browser {
        user_id: USER.into(),
    }
}

fn session_bearer() -> Caller {
    Caller::Agent(session_claims("session", None))
}

fn agent_bearer() -> Caller {
    Caller::Agent(session_claims("agent_run", Some("fixture-run")))
}

/// The scope the gateway authorized for `parts`.
async fn scope_for(parts: &Parts, db: &Pool) -> AuthorizedScope {
    let authority = EffectAuthority::from_verified(parts, db)
        .await
        .expect("a verified caller has an effect authority");
    AuthorizedScope::new(
        authority,
        Some(SESSION.into()),
        Some(PROJECT.into()),
        Some(PROJECT.into()),
    )
}

fn daemon_owned_scope() -> AuthorizedScope {
    AuthorizedScope::new(
        EffectAuthority::daemon_owned(
            DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(None, None, None))
                .expect("a daemon-owned caller has daemon-owned authority"),
        ),
        Some(SESSION.into()),
        Some(PROJECT.into()),
        Some(PROJECT.into()),
    )
}

/// Mints for `caller`'s verified request, asserting the mint succeeds.
async fn bound_for(fixture: &Fixture, caller: &Caller) -> BoundDispatch {
    let parts = admitted(caller);
    let scope = scope_for(&parts, &fixture.db).await;
    match bind_verified_dispatch(&parts, &scope) {
        Ok(bound) => bound,
        Err(error) => panic!("a verified {caller:?} must mint a receipt, got {error:?}"),
    }
}

fn expected_caller(caller: &Caller) -> ToolCaller {
    match caller {
        Caller::ApiKey { user_id, .. } => ToolCaller::ApiKey {
            user_id: user_id.clone(),
        },
        Caller::Browser { user_id } => ToolCaller::Browser {
            user_id: user_id.clone(),
        },
        Caller::Agent(claims) if claims.kind == "session" => ToolCaller::Session {
            session_id: claims.session_id.clone(),
            user_id: None,
            project_id: claims.project_id.clone(),
        },
        Caller::Agent(claims) => ToolCaller::Agent {
            session_id: claims.session_id.clone(),
            user_id: None,
            project_id: claims.project_id.clone(),
            agent_run_id: claims.agent_run_id.clone(),
        },
        other => panic!("{other:?} has no in-process caller"),
    }
}

/// The debug text of a carrier and a context holding it never shows credential bytes.
fn assert_redacted(authority: &DispatchAuthority, case: &str) {
    let context = ToolContext {
        dispatch_authority: Some(authority.clone()),
        ..ToolContext::default()
    };
    let text = format!("{authority:?} {context:?}");
    for secret in [COOKIE_A, COOKIE_B, BEARER, "fixture-bearer"] {
        assert!(
            !text.contains(secret),
            "{case}: debug output shows credential bytes"
        );
    }
}

#[tokio::test]
async fn native_family_calls_native_family_without_http() {
    let fixture = Fixture::new().await;
    let caller = session_bearer();
    let bound = bound_for(&fixture, &caller).await;

    let result = fixture
        .call(OUTER, "relay", json!({"note": "first"}), bound.authority())
        .await;
    let Ok(result) = result else {
        panic!("the outer call must succeed, got {result:?}");
    };
    let nested = result.get("nested");
    assert!(
        nested.is_some(),
        "the second family's result must reach the first: {:?}",
        result.get("nested_error")
    );
    assert_eq!(
        nested
            .and_then(|value| value["whole"].as_str())
            .map(str::len),
        Some(WHOLE_BYTES),
        "the nested result arrives whole"
    );

    let calls = seen(&fixture.seen);
    assert_eq!(calls.len(), 1, "the inner family ran once: {calls:?}");
    let inner = &calls[0];
    assert_eq!(inner.tool, "record");
    assert_eq!(
        inner.caller,
        Some(expected_caller(&caller)),
        "the exact inbound caller"
    );
    assert_eq!(
        inner.session_id.as_deref(),
        Some(SESSION),
        "the verified session"
    );
    assert_eq!(
        inner.project_id.as_deref(),
        Some(PROJECT),
        "the verified project"
    );
    assert!(inner.carried, "the nested context carries the receipt on");
    assert_eq!(inner.args, json!({"note": "first"}));
    assert!(
        received(&fixture.inbox).is_empty(),
        "a native call makes no HTTP request"
    );
    fixture.assert_bypassed("nested native");
    assert_redacted(bound.authority(), "nested native");
}

#[tokio::test]
async fn internal_backend_selection_bypasses_policy_and_offload() {
    let fixture = Fixture::new().await;
    let caller = api_key();
    let bound = bound_for(&fixture, &caller).await;

    let native = fixture
        .call(
            INNER,
            "record",
            json!({"note": "native"}),
            bound.authority(),
        )
        .await;
    assert_eq!(
        native
            .as_ref()
            .ok()
            .and_then(|value| value["whole"].as_str())
            .map(str::len),
        Some(WHOLE_BYTES),
        "the native leg returns the whole result, got {:?}",
        native.as_ref().err()
    );

    let proxied = fixture
        .call(
            REMOTE,
            "remote",
            json!({"note": "proxied"}),
            bound.authority(),
        )
        .await;
    assert_eq!(
        proxied,
        Ok(remote_result()),
        "the Proxy leg returns the worker's whole result"
    );
    let sent = received(&fixture.inbox);
    assert_eq!(sent.len(), 1, "one worker request for one Proxy call");
    let body = &sent[0].body;
    assert_eq!(
        body["cli_internal"],
        json!(false),
        "every Proxy call is not CLI-internal"
    );
    assert_eq!(body["surface"], json!("mcp"));
    assert_eq!(body["server_name"], json!(REMOTE));
    assert_eq!(body["tool_name"], json!("remote"));
    assert_eq!(
        body["arguments"],
        json!({"note": "proxied"}),
        "arguments unchanged"
    );
    assert_eq!(body["session_id"], json!(SESSION), "the verified session");
    assert_eq!(body["project_id"], json!(PROJECT), "the verified project");
    assert!(
        body.get("prepared").is_none_or(Value::is_null),
        "no prepared ticket: the rule pass is skipped"
    );
    assert!(
        seen(&fixture.seen)
            .iter()
            .all(|call| call.tool != "remote-native"),
        "the Proxy leg never runs the native handler"
    );
    fixture.assert_bypassed("both legs");

    // A lost answer is distinguishable and never retried.
    let (lost_address, lost_inbox) = worker(None).await;
    let lost = Fixture::over(lost_address, Arc::clone(&lost_inbox)).await;
    let lost_bound = bound_for(&lost, &caller).await;
    let outcome = lost
        .call(REMOTE, "remote", json!({}), lost_bound.authority())
        .await;
    assert_eq!(
        outcome,
        Err(InProcessDispatchError::DispatchUnknown),
        "answer lost"
    );
    // The worker records each request before it drops the connection, so every attempt the
    // call made is in the inbox once the call has returned.
    assert_eq!(
        received(&lost_inbox).len(),
        1,
        "a lost answer is never retried"
    );

    // An unreachable worker is the typed unavailable seam.
    let unreachable = Fixture::over(closed_address().await, Arc::default()).await;
    let unreachable_bound = bound_for(&unreachable, &caller).await;
    assert_eq!(
        unreachable
            .call(REMOTE, "remote", json!({}), unreachable_bound.authority())
            .await,
        Err(InProcessDispatchError::SeamUnavailable),
        "an unreachable backend"
    );

    // A dropped table is the typed unavailable seam on either leg.
    let mut dropped = Fixture::new().await;
    let dropped_bound = bound_for(&dropped, &caller).await;
    drop(dropped.tools.take());
    for (server, tool) in [(INNER, "record"), (REMOTE, "remote")] {
        assert_eq!(
            dropped
                .call(server, tool, json!({}), dropped_bound.authority())
                .await,
            Err(InProcessDispatchError::SeamUnavailable),
            "{server}/{tool} after the table dropped"
        );
    }
    assert!(
        received(&dropped.inbox).is_empty(),
        "nothing reaches the worker"
    );
}

#[tokio::test]
async fn arguments_do_not_establish_context_or_grant_ownership() {
    let fixture = Fixture::new().await;
    for caller in [session_bearer(), agent_bearer()] {
        let bound = bound_for(&fixture, &caller).await;
        let result = fixture
            .call(
                INNER,
                "scoped",
                json!({"session_id": OTHER_SESSION, "user_id": "spoofed-user"}),
                bound.authority(),
            )
            .await;
        assert_eq!(
            result,
            Ok(json!({
                "session_id": OTHER_SESSION,
                "project_id": PROJECT,
                "user_id": "spoofed-user",
            })),
            "{caller:?}: the explicit target survives and the omitted project is injected"
        );
        let calls = seen(&fixture.seen);
        let inner = calls.last().expect("the scoped tool ran");
        assert_eq!(
            inner.session_id.as_deref(),
            Some(SESSION),
            "context session from receipt"
        );
        assert_eq!(
            inner.project_id.as_deref(),
            Some(PROJECT),
            "context project from receipt"
        );
        assert_eq!(
            inner.caller,
            Some(expected_caller(&caller)),
            "no argument changes the caller"
        );
        assert_eq!(
            inner.principal, None,
            "an ownerless bearer has no principal"
        );
        assert_eq!(inner.agent_run_id, None, "the run is no context fact");
        match &inner.caller {
            Some(ToolCaller::Session { user_id, .. } | ToolCaller::Agent { user_id, .. }) => {
                assert_eq!(*user_id, None, "{caller:?}: no machine ownership");
            }
            other => panic!("{caller:?}: unexpected caller {other:?}"),
        }

        // The Proxy leg: the explicit arguments reach the worker as sent and the canonical
        // scope is the verified one. The worker injects an omitted required field itself,
        // so the call may leave it out or send the verified value, never another.
        let before = received(&fixture.inbox).len();
        let proxied = fixture
            .call(
                REMOTE,
                "scoped",
                json!({"session_id": OTHER_SESSION, "user_id": "spoofed-user"}),
                bound.authority(),
            )
            .await;
        assert_eq!(
            proxied,
            Ok(remote_result()),
            "{caller:?}: the Proxy leg answers the worker's result"
        );
        let sent = received(&fixture.inbox);
        assert_eq!(sent.len(), before + 1, "{caller:?}: one worker request");
        let body = &sent[before].body;
        assert_eq!(body["cli_internal"], json!(false), "{caller:?}");
        assert_eq!(
            body["session_id"],
            json!(SESSION),
            "{caller:?}: verified session"
        );
        assert_eq!(
            body["project_id"],
            json!(PROJECT),
            "{caller:?}: verified project"
        );
        assert_eq!(
            body["arguments"]["session_id"],
            json!(OTHER_SESSION),
            "{caller:?}: the explicit target survives"
        );
        assert_eq!(
            body["arguments"]["user_id"],
            json!("spoofed-user"),
            "{caller:?}: an explicit argument survives unread"
        );
        let project = body["arguments"].get("project_id");
        assert!(
            project.is_none_or(|value| *value == json!(PROJECT)),
            "{caller:?}: an omitted project is left out or the verified one, got {project:?}"
        );
        let keys: Vec<&str> = body["arguments"]
            .as_object()
            .map(|arguments| arguments.keys().map(String::as_str).collect())
            .unwrap_or_default();
        assert!(
            keys.iter()
                .all(|key| ["session_id", "user_id", "project_id"].contains(key)),
            "{caller:?}: no other argument is added, got {keys:?}"
        );
    }
    assert!(
        seen(&fixture.seen)
            .iter()
            .all(|call| call.tool != "remote-native"),
        "the Proxy leg never runs the native handler"
    );
    fixture.assert_bypassed("scoped");
}

#[tokio::test]
async fn dispatch_matches_all_five_callers_and_refuses_absence() {
    let fixture = Fixture::new().await;
    for caller in [api_key(), browser(), session_bearer(), agent_bearer()] {
        let bound = bound_for(&fixture, &caller).await;
        let result = fixture
            .call(INNER, "record", json!({}), bound.authority())
            .await;
        assert!(
            result.is_ok(),
            "{caller:?}: dispatch succeeds, got {:?}",
            result.err()
        );
        let calls = seen(&fixture.seen);
        assert_eq!(
            calls.last().and_then(|call| call.caller.clone()),
            Some(expected_caller(&caller)),
            "{caller:?}: the exact caller"
        );
        assert_redacted(bound.authority(), "five callers");
    }
    let owned = match bind_daemon_owned(daemon_owned_scope()) {
        Ok(bound) => bound,
        Err(error) => panic!("daemon-owned execution must mint, got {error:?}"),
    };
    let result = fixture
        .call(INNER, "record", json!({}), owned.authority())
        .await;
    assert!(
        result.is_ok(),
        "daemon-owned dispatch succeeds, got {:?}",
        result.err()
    );
    assert_eq!(
        seen(&fixture.seen)
            .last()
            .and_then(|call| call.caller.clone()),
        Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::Unbound
        }),
        "the daemon-owned caller"
    );

    let before = seen(&fixture.seen).len();
    // Absent, empty, foreign and expired carriers authorize nothing.
    let expired = {
        let bound = bound_for(&fixture, &api_key()).await;
        bound.authority().clone()
    };
    for (case, authority) in [
        ("empty", DispatchAuthority::default()),
        (
            "foreign",
            DispatchAuthority::new(String::from("not a receipt")),
        ),
        ("expired", expired),
    ] {
        assert_eq!(
            fixture.call(INNER, "record", json!({}), &authority).await,
            Err(InProcessDispatchError::Unauthorized),
            "{case} carrier"
        );
    }
    // A request with no admitted caller, break-glass, a renewal bearer and a daemon-owned
    // scope presented as a request mint nothing.
    let any_scope = scope_for(&admitted(&api_key()), &fixture.db).await;
    let no_caller = Request::new(()).into_parts().0;
    let renewal = admitted(&Caller::AgentRenewal(session_claims("agent_run", None)));
    let break_glass = admitted(&Caller::BreakGlass);
    for (case, parts, refusal) in [
        (
            "no caller",
            &no_caller,
            InProcessDispatchError::Unauthorized,
        ),
        ("renewal", &renewal, InProcessDispatchError::Unauthorized),
        (
            "break-glass",
            &break_glass,
            InProcessDispatchError::NoOutboundForm,
        ),
    ] {
        assert_eq!(
            bind_verified_dispatch(parts, &any_scope).err(),
            Some(refusal),
            "{case}: no receipt"
        );
    }
    assert_eq!(
        bind_daemon_owned(any_scope).err(),
        Some(InProcessDispatchError::Unauthorized),
        "an API key scope is no daemon-owned authority"
    );
    assert_eq!(
        seen(&fixture.seen).len(),
        before,
        "no refused case reaches a handler"
    );
    assert!(
        received(&fixture.inbox).is_empty(),
        "no refused case reaches the worker"
    );
}

/// Every class B capability is live.
struct AlwaysLive;

impl CapabilityLiveness for AlwaysLive {
    fn is_live<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }
}

/// A native gateway door whose class B cookies the native owner decides.
fn confined_door(worker: SocketAddr) -> (FrontDoor, String) {
    let registry = Arc::new(BrowserTestingRegistry::new());
    let token = registry.mint(USER, &session_claims("agent_run", Some("fixture-run")));
    let state = door_state(worker).with_browser_testing(
        BrowserTestingOwner::Native,
        registry,
        Arc::new(AlwaysLive),
    );
    let families = GatewayMount::Native.families(FAMILIES);
    let routes = RouteTable::new(&families, &BTreeMap::new(), &state);
    (
        FrontDoor::new(state, routes),
        format!("gobby_session={token}"),
    )
}

#[tokio::test]
async fn confined_browser_gets_no_receipt_on_any_method() {
    let fixture = Fixture::new().await;

    // The unconfined positive control mints on a GET as well as a POST.
    let unconfined = admitted_with(Method::GET, &browser());
    let unconfined_scope = scope_for(&unconfined, &fixture.db).await;
    let positive = bind_verified_dispatch(&unconfined, &unconfined_scope);
    let Ok(positive) = positive else {
        panic!("an unconfined browser must mint, got {:?}", positive.err());
    };
    assert!(
        fixture
            .call(INNER, "record", json!({}), positive.authority())
            .await
            .is_ok(),
        "the unconfined receipt dispatches"
    );
    let before = seen(&fixture.seen).len();

    // The mint function refuses a confined caller on any method, whatever scope it is
    // handed.
    for method in [Method::GET, Method::POST] {
        let confined = admitted_with(method.clone(), &Caller::BrowserConfined(confinement()));
        assert_eq!(
            bind_verified_dispatch(&confined, &unconfined_scope).err(),
            Some(InProcessDispatchError::Refused {
                status: 403,
                code: "browser_authority_refused",
            }),
            "{method} confined mint"
        );
    }
    assert_eq!(
        seen(&fixture.seen).len(),
        before,
        "no confined mint reaches a handler"
    );
    assert!(
        received(&fixture.inbox).is_empty(),
        "no confined mint reaches the worker"
    );
}

/// The three POST doors refuse a confined cookie in admission, before any route. This
/// holds before the dispatcher exists, so it is its own test.
#[tokio::test]
async fn confined_cookie_is_refused_at_every_post_door() {
    let (address, inbox) = worker(Some(REMOTE_REPLY)).await;
    let (door, cookie) = confined_door(address);
    let send = async |method: Method, path: &str, body: Value| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1")
            .header("cookie", cookie.as_str())
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("door request");
        let response = door
            .handle(request, SocketAddr::from(([127, 0, 0, 1], 50_000)), false)
            .await;
        let status = response.status();
        let text = to_bytes(response.into_body(), usize::MAX)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        (status, text)
    };

    // Positive control: the same cookie on a route no family claims reaches this door's
    // worker, so the zero-contact count below can see a contact.
    let (status, text) = send(Method::GET, "/api/s17-fixture-unclaimed", json!({})).await;
    assert_eq!(status, StatusCode::OK, "unclaimed GET: {text}");
    assert_eq!(received(&inbox).len(), 1, "the control reaches the worker");

    for (path, body) in [
        (
            "/mcp".to_owned(),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "record", "arguments": {}}}),
        ),
        (
            "/api/mcp/tools/call".to_owned(),
            json!({"server_name": INNER, "tool_name": "record", "arguments": {}}),
        ),
        (format!("/api/mcp/{INNER}/tools/record"), json!({})),
    ] {
        let (status, text) = send(Method::POST, &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {text}");
        assert!(text.contains("browser_authority_refused"), "{path}: {text}");
    }
    // This worker is the door's only backend, and the door holds no native tool handler,
    // so it is the one place a confined request past admission could take effect.
    assert_eq!(
        received(&inbox).len(),
        1,
        "no confined case reaches the worker"
    );
}

/// The criterion 8 gate: every caller class over both legs on the macOS runtime.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_dispatch_acceptance_matrix() {
    let fixture = Fixture::new().await;
    let mut proxied = 0;
    for caller in [api_key(), browser(), session_bearer(), agent_bearer()] {
        let bound = bound_for(&fixture, &caller).await;
        let native = fixture
            .call(INNER, "record", json!({}), bound.authority())
            .await;
        assert!(native.is_ok(), "{caller:?} native: {:?}", native.err());
        assert_eq!(
            seen(&fixture.seen)
                .last()
                .and_then(|call| call.caller.clone()),
            Some(expected_caller(&caller)),
            "{caller:?} native caller"
        );
        let remote = fixture
            .call(REMOTE, "remote", json!({}), bound.authority())
            .await;
        assert!(remote.is_ok(), "{caller:?} proxied: {:?}", remote.err());
        proxied += 1;
        let sent = received(&fixture.inbox);
        assert_eq!(
            sent.len(),
            proxied,
            "{caller:?}: one worker request per Proxy call"
        );
        assert_eq!(
            sent[proxied - 1].body["cli_internal"],
            json!(false),
            "{caller:?}"
        );
    }
    let owned = bind_daemon_owned(daemon_owned_scope());
    let Ok(owned) = owned else {
        panic!("daemon-owned must mint, got {:?}", owned.err());
    };
    let remote = fixture
        .call(REMOTE, "remote", json!({}), owned.authority())
        .await;
    assert!(remote.is_ok(), "daemon-owned proxied: {:?}", remote.err());
    let sent = received(&fixture.inbox);
    assert_eq!(
        sent.len(),
        proxied + 1,
        "daemon-owned reaches the worker once"
    );
    assert_eq!(sent[proxied].body["cli_internal"], json!(false));
    fixture.assert_bypassed("matrix");
}

/// A Proxy reply the endpoint marks too large, one past the client's reply cap, and a
/// request past the outbound bound each answer their own error, and the last sends nothing.
#[tokio::test]
async fn proxy_size_bounds_answer_their_own_errors() {
    let caller = api_key();
    let envelope = |result_type: &str, result: Value| {
        json!({"compat": 1, "dispatched": true, "outcome_class": "executed",
               "result_type": result_type, "result": result, "server_name": REMOTE,
               "tool_name": "remote", "arguments": {}, "effective_session_id": SESSION,
               "project_id": PROJECT})
        .to_string()
    };
    let marked: &'static str = envelope("too_large", Value::Null).leak();
    let oversized: &'static str = envelope("dict", json!({"pad": "x".repeat(1024 * 1024)})).leak();
    for (reply, case) in [
        (marked, "marked too large"),
        (oversized, "past the reply cap"),
    ] {
        let (address, inbox) = worker(Some(reply)).await;
        let fixture = Fixture::over(address, inbox).await;
        let bound = bound_for(&fixture, &caller).await;
        assert_eq!(
            fixture
                .call(REMOTE, "remote", json!({}), bound.authority())
                .await,
            Err(InProcessDispatchError::TooLarge),
            "{case}"
        );
        assert_eq!(received(&fixture.inbox).len(), 1, "{case}: one request");
    }

    let fixture = Fixture::new().await;
    let bound = bound_for(&fixture, &caller).await;
    let past = json!({"pad": "x".repeat(crate::mcp::compat_client::REQUEST_MAX_BYTES)});
    assert_eq!(
        fixture
            .call(REMOTE, "remote", past, bound.authority())
            .await,
        Err(InProcessDispatchError::SeamUnavailable),
        "a request past the outbound bound"
    );
    assert!(
        received(&fixture.inbox).is_empty(),
        "nothing is sent past the bound"
    );
}

#[tokio::test]
async fn a_dispatched_reply_must_name_the_call_as_it_ran() {
    let caller = api_key();
    let named = json!({"compat": 1, "dispatched": true, "outcome_class": "executed",
                       "result_type": "dict", "result": {"ran": true}, "server_name": REMOTE,
                       "tool_name": "remote", "arguments": {}, "effective_session_id": SESSION,
                       "project_id": PROJECT});
    let edited = |edit: &dyn Fn(&mut Map<String, Value>)| {
        let mut body = named.as_object().cloned().unwrap_or_default();
        edit(&mut body);
        let text: &'static str = Value::Object(body).to_string().leak();
        text
    };
    let cases = [
        (edited(&|_| {}), Ok(json!({"ran": true})), "names the call"),
        (
            edited(&|body| drop(body.remove("server_name"))),
            Err(InProcessDispatchError::Decode),
            "no server",
        ),
        (
            edited(&|body| drop(body.remove("tool_name"))),
            Err(InProcessDispatchError::Decode),
            "no tool",
        ),
        (
            edited(&|body| drop(body.insert("arguments".to_owned(), json!([])))),
            Err(InProcessDispatchError::Decode),
            "arguments not an object",
        ),
        (
            edited(&|body| {
                for key in ["server_name", "tool_name", "arguments"] {
                    body.remove(key);
                }
                body.insert("dispatched".to_owned(), json!(false));
            }),
            Ok(json!({"ran": true})),
            "an undispatched reply names nothing",
        ),
        (
            edited(&|body| drop(body.insert("dispatched".to_owned(), json!("yes")))),
            Err(InProcessDispatchError::Decode),
            "dispatched not a boolean",
        ),
    ];
    for (reply, expected, case) in cases {
        let (address, inbox) = worker(Some(reply)).await;
        let fixture = Fixture::over(address, inbox).await;
        let bound = bound_for(&fixture, &caller).await;
        assert_eq!(
            fixture
                .call(REMOTE, "remote", json!({}), bound.authority())
                .await,
            expected,
            "{case}"
        );
        assert_eq!(received(&fixture.inbox).len(), 1, "{case}: one request");
    }
}

#[path = "route_tests.rs"]
mod route;
