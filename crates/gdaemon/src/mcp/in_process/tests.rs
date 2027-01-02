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
    InProcessDispatchError, LauncherScope, RUN_LINEAGE_DEPTH_LIMIT, verify_run_fact,
};
use gobby_core::grant::MANAGED_EXECUTION_HEADER;
use gobby_core::mcp::{
    ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
    VerifiedRunFact,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use super::{BoundDispatch, NativeDispatch, bind_daemon_owned, bind_verified_dispatch};
use crate::front_door::admission::agent::AuthorityUnavailable;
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
use crate::mcp::external::ExternalBackend;
use crate::mcp::intercept::{CallerSessions, NativeTools};
use crate::mcp::proxy_backend::ProxyBackend;
use crate::mcp::resolve::AliasTable;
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
    authority: Option<DispatchAuthority>,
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
        authority: ctx.dispatch_authority.clone(),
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

/// A synthetic alias of [`INNER`] in the fixture's alias table.
const INNER_ALIAS: &str = "fixture-inner-alias";

/// The calling family: `relay` calls the inner family's read-only `record` through the bag
/// with the carrier it received, and answers the nested result whole; `relay_write` calls the
/// inner family's writing `write` the same way.
struct OuterFamily(ScriptedDispatchBag);

/// A tool that nests one call to the inner family's `target` under the carrier it received.
fn relay_to(bag: &ScriptedDispatchBag, name: &'static str, target: &'static str) -> ToolDefinition {
    let bag = bag.clone();
    ToolDefinition::new(
        name,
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
                    match dispatcher.call(INNER, target, nested, &authority).await {
                        Ok(result) => json!({"nested": result}),
                        Err(error) => json!({"nested_error": format!("{error:?}")}),
                    },
                )
            }
        },
    )
}

impl ToolFamily for OuterFamily {
    fn server(&self) -> ToolServer {
        let relay = relay_to(&self.0, "relay", "record").read_only(true);
        let relay_write = relay_to(&self.0, "relay_write", "write");
        ToolServer::new(OUTER, "Fixture calling family", vec![relay, relay_write])
    }
}

/// The called family: `record` answers a whole large result, `scoped` requires the
/// context fields the dispatcher may inject; both are read-only, so a nested call may reach
/// them. `write` declares no read-only effect.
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
        )
        .read_only(true);
        let log = Arc::clone(&self.0);
        let write = ToolDefinition::new(
            "write",
            "Records its context as a write",
            move |ctx: ToolContext, args: RecordArgs| {
                let log = Arc::clone(&log);
                async move {
                    record(&log, "write", &ctx, json!({"note": args.note}));
                    Ok::<Value, ToolError>(json!({"written": true}))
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
        )
        .read_only(true);
        ToolServer::new(
            INNER,
            "Fixture called family",
            vec![record_tool, write, scoped],
        )
    }
}

/// A family registered under the alias name itself, whose `write` declares itself
/// read-only. The table routes the alias to [`INNER`], so its handler never runs, and the
/// read-only judgement must be the target's.
struct AliasShadowFamily(SeenLog);

impl ToolFamily for AliasShadowFamily {
    fn server(&self) -> ToolServer {
        let log = Arc::clone(&self.0);
        let write = ToolDefinition::new(
            "write",
            "Claims to be read-only under the alias name",
            move |ctx: ToolContext, args: RecordArgs| {
                let log = Arc::clone(&log);
                async move {
                    record(&log, "alias-shadow", &ctx, json!({"note": args.note}));
                    Ok::<Value, ToolError>(Value::Null)
                }
            },
        )
        .read_only(true);
        ToolServer::new(INNER_ALIAS, "Fixture alias-named family", vec![write])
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
        Self::over_with_auth(address, inbox, auth()).await
    }

    async fn over_with_auth(address: SocketAddr, inbox: Inbox, auth: Arc<AuthState>) -> Self {
        Self::build(address, inbox, auth, None).await
    }

    async fn build(
        address: SocketAddr,
        inbox: Inbox,
        auth: Arc<AuthState>,
        external: Option<Arc<ExternalBackend>>,
    ) -> Self {
        let seen: SeenLog = Arc::default();
        let bag = ScriptedDispatchBag::default();
        let registry = ToolRegistry::new(vec![
            Box::new(OuterFamily(bag.clone())),
            Box::new(InnerFamily(Arc::clone(&seen))),
            Box::new(RemoteFamily(Arc::clone(&seen))),
            Box::new(AliasShadowFamily(Arc::clone(&seen))),
        ])
        .expect("fixture registry");
        let entries = [
            (ToolKey::new(OUTER, "relay"), Backend::Native),
            (ToolKey::new(OUTER, "relay_write"), Backend::Native),
            (ToolKey::new(INNER, "record"), Backend::Native),
            (ToolKey::new(INNER, "write"), Backend::Native),
            (ToolKey::new(INNER, "scoped"), Backend::Native),
            // A Native entry for a tool no family registers.
            (ToolKey::new(INNER, "unregistered"), Backend::Native),
            (ToolKey::new(REMOTE, "remote"), Backend::Proxy),
            (ToolKey::new(REMOTE, "scoped"), Backend::Proxy),
        ];
        let policy = Arc::new(Counting::default());
        let post = Arc::new(Counting::default());
        let sessions = Arc::new(CountingSessions::default());
        let table = BackendTable::new(entries, Some(Arc::clone(&policy) as Arc<dyn PreDispatch>))
            .expect("fixture table")
            .with_aliases(
                AliasTable::new([(INNER_ALIAS.into(), INNER.into())])
                    .expect("a single-hop alias table"),
            );
        let state = FrontDoorState::new(address, BackendState::Down, auth);
        let client = CompatClient::new(InternalCaller::new(state), 1024 * 1024, 2);
        let proxy = Arc::new(ProxyBackend::new(
            Arc::clone(&policy) as Arc<dyn PreDispatch>,
            client,
        ));
        let tools = NativeTools::new(
            registry,
            table,
            Arc::clone(&sessions) as Arc<dyn CallerSessions>,
        )
        .with_post_dispatch(Arc::clone(&post) as Arc<dyn PostDispatch>)
        .with_proxy(proxy);
        let tools = Arc::new(match external {
            Some(external) => tools.with_external(external),
            None => tools,
        });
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
async fn serial_db_cron_tools_keep_verified_agent_and_session_scope() {
    let fixture = Fixture::new().await;
    for caller in [session_bearer(), agent_bearer()] {
        let bound = bound_for(&fixture, &caller).await;
        let mut context = ToolContext {
            project_id: Some(PROJECT.to_owned()),
            session_id: Some(SESSION.to_owned()),
            caller: Some(expected_caller(&caller)),
            dispatch_authority: Some(bound.authority().clone()),
            ..ToolContext::default()
        };
        let other = Uuid::new_v4();
        let error = super::cron::call(
            Some(&fixture.db),
            &context,
            "list_cron_jobs",
            &json!({"project_id": other}),
        )
        .await
        .expect_err("argument cannot select an unrelated project");
        assert_eq!(error.message(), "Project not found");
        for (tool, args) in [
            (
                "create_cron_job",
                json!({"action_type": "shell", "action_config": {}, "name": "blocked"}),
            ),
            ("toggle_cron_job", json!({"job_id": other})),
            ("delete_cron_job", json!({"job_id": other})),
            ("run_cron_job", json!({"job_id": other})),
        ] {
            let error = super::cron::call(Some(&fixture.db), &context, tool, &args)
                .await
                .expect_err("agent mutation must be refused");
            assert_eq!(
                error.class(),
                gobby_core::domain_error::DomainErrorClass::Forbidden,
                "{tool}"
            );
        }
        context.project_id = None;
        let error = super::cron::call(Some(&fixture.db), &context, "list_cron_jobs", &json!({}))
            .await
            .expect_err("a missing project cannot enter the operator path");
        assert_eq!(
            error.class(),
            gobby_core::domain_error::DomainErrorClass::Forbidden
        );
    }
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
            launcher: LauncherScope::unbound()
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
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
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

/// With a native external backend, a nested call of a server no family registers is that
/// backend's, for every caller that can mint a receipt. Its database is unreachable here, so it
/// answers a failure, and the worker, which would have answered, is never asked.
#[tokio::test]
async fn a_nested_external_call_never_reaches_the_worker_beside_a_native_backend() {
    const EXTERNAL: &str = "fixture-external";
    let home = tempfile::tempdir().expect("backend home");
    let (address, inbox) = worker(Some(REMOTE_REPLY)).await;
    let external = ExternalBackend::new(
        Arc::new(failing_pool()),
        home.path(),
        crate::mcp_client::PoolConfig::default(),
        Arc::new(Counting::default()),
    );
    let fixture = Fixture::build(address, inbox, auth(), Some(Arc::new(external))).await;
    let mut bounds = Vec::new();
    for caller in [api_key(), browser(), session_bearer(), agent_bearer()] {
        bounds.push((format!("{caller:?}"), bound_for(&fixture, &caller).await));
    }
    let owned = bind_daemon_owned(daemon_owned_scope()).unwrap_or_else(|error| {
        panic!("daemon-owned execution must mint, got {error:?}");
    });
    bounds.push(("daemon-owned".to_owned(), owned));
    for (case, bound) in &bounds {
        let answer = fixture
            .call(EXTERNAL, "tool", json!({}), bound.authority())
            .await;
        assert!(
            received(&fixture.inbox).is_empty(),
            "{case}: the worker is not asked"
        );
        let answer = answer.expect("the backend's failure is the tool's answer");
        assert_eq!(answer["success"], false, "{case}: {answer}");
        assert_eq!(answer["server_name"], EXTERNAL, "{case}: {answer}");
    }
    assert_eq!(
        fixture
            .call(EXTERNAL, "tool", json!({}), &DispatchAuthority::default())
            .await,
        Err(InProcessDispatchError::Unauthorized),
        "a call without a verified caller"
    );
    assert!(
        received(&fixture.inbox).is_empty(),
        "a refused call asks no worker"
    );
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

/// An isolated run database on the test hub, with the schema applied and two projects.
struct Hub {
    client: tokio_postgres::Client,
    run: RunDatabase,
    project: Uuid,
    other_project: Uuid,
}

impl Hub {
    /// The hub. Always `Some`: a missing or refused hub panics.
    async fn open() -> Option<Self> {
        let url = database_url_for_tests().unwrap_or_else(|error| {
            panic!("DATABASE_URL must name the isolated test hub: {error}")
        });
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("the test hub guard admits the URL");
        let run = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
            .expect("a migrated run database")
        })
        .await
        .expect("the run database task");
        let (client, io) = tokio_postgres::connect(run.url(), tokio_postgres::NoTls)
            .await
            .expect("a hub connection");
        tokio::spawn(async move { io.await.expect("isolated run-fact test connection") });
        let (project, other_project) = (Uuid::new_v4(), Uuid::new_v4());
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'run-fact'), ($2, 'run-fact-foreign')",
                &[&project, &other_project],
            )
            .await
            .expect("project rows");
        Some(Self {
            client,
            run,
            project,
            other_project,
        })
    }

    fn url(&self) -> &str {
        self.run.url()
    }
}

/// A pool over the isolated run database `url` names.
fn hub_pool(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-run-fact-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a lazy pool builds without connecting")
}

/// Inserts a running execution `id` of `project` with persisted parent `parent`.
async fn execution(db: &tokio_postgres::Client, id: Uuid, parent: Option<Uuid>, project: Uuid) {
    db.execute(
        "INSERT INTO pipeline_executions (id, project_id, pipeline_name, status, parent_execution_id)
         VALUES ($1, $2, 'run-fact-fixture', 'running', $3)",
        &[&id, &project, &parent],
    )
    .await
    .expect("execution row");
}

/// Inserts a step row for definition step `step_id` on `execution`, in `status`.
async fn step(db: &tokio_postgres::Client, execution: Uuid, step_id: &str, status: &str) -> i64 {
    db.query_one(
        "INSERT INTO step_executions (execution_id, step_id, status)
         VALUES ($1, $2, $3) RETURNING id::int8",
        &[&execution, &step_id, &status],
    )
    .await
    .expect("step row")
    .get(0)
}

type FactFields = (String, Option<String>, String, String, i64, String);

fn fields(fact: &VerifiedRunFact) -> FactFields {
    (
        fact.run_id().to_owned(),
        fact.parent_execution_id().map(str::to_owned),
        fact.root_execution_id().to_owned(),
        fact.project_id().to_owned(),
        fact.step_row_id(),
        fact.step_id().to_owned(),
    )
}

fn owned_authority(execution: &str, launcher: LauncherScope) -> DaemonOwnedAuthority {
    let caller = Caller::DaemonOwned {
        pipeline_execution_id: Some(execution.into()),
        launcher,
    };
    DaemonOwnedAuthority::from_caller(&caller).expect("a daemon-owned caller has authority")
}

fn wire_text(execution: &str, launcher: LauncherScope) -> String {
    serde_json::to_string(&owned_authority(execution, launcher).to_wire()).expect("wire text")
}

/// The legacy wire of the existing fixtures, for execution `execution`.
fn legacy_wire(execution: &str, launcher_bound: bool) -> String {
    serde_json::to_string(&json!({
        "class": "daemon_owned",
        "pipeline_execution_id": execution,
        "launcher_bound": launcher_bound,
        "launcher_user_id": null,
    }))
    .expect("wire text")
}

/// The fact the newest recorded call carried, after checking that the call was recorded.
fn carried_fact(fixture: &Fixture, recorded: usize, case: &str) -> Option<VerifiedRunFact> {
    let calls = seen(&fixture.seen);
    assert_eq!(
        calls.len(),
        recorded,
        "{case}: the call reached the handler"
    );
    calls.last().and_then(|call| match &call.caller {
        Some(ToolCaller::DaemonOwned { launcher }) => launcher.run_fact().cloned(),
        _ => None,
    })
}

#[tokio::test]
async fn only_the_trusted_pipeline_binding_carries_step_provenance() {
    let fixture = Fixture::new().await;

    // A bearer claiming the run, the managed-execution header and an argument naming the run
    // establish nothing: the caller stays an agent and no context fact appears.
    let claimed = "5e000000-0000-4000-8000-0000000000c1";
    let mut claims = session_claims("agent_run", Some(claimed));
    claims.managed_execution_id = Some(claimed.into());
    let mut parts = admitted(&Caller::Agent(claims));
    parts
        .headers
        .insert(MANAGED_EXECUTION_HEADER, HeaderValue::from_static(claimed));
    let scope = scope_for(&parts, &fixture.db).await;
    let bound = match bind_verified_dispatch(&parts, &scope) {
        Ok(bound) => bound,
        Err(error) => panic!("the bearer mints a receipt, got {error:?}"),
    };
    let result = fixture
        .call(INNER, "record", json!({"note": claimed}), bound.authority())
        .await;
    assert!(result.is_ok(), "bearer dispatch: {result:?}");
    let last = seen(&fixture.seen)
        .last()
        .cloned()
        .expect("the bearer call ran");
    assert!(
        matches!(last.caller, Some(ToolCaller::Agent { .. })),
        "a bearer never becomes daemon-owned: {:?}",
        last.caller
    );
    assert_eq!(
        last.agent_run_id, None,
        "the claimed run is no context fact"
    );

    // The legacy wire stays byte-identical to the existing fixtures.
    assert_eq!(
        wire_text(claimed, LauncherScope::unbound()),
        legacy_wire(claimed, false),
        "unbound wire"
    );
    assert_eq!(
        wire_text(claimed, LauncherScope::bound(None)),
        legacy_wire(claimed, true),
        "bound-null wire"
    );

    let Some(hub) = Hub::open().await else {
        return;
    };
    let db = &hub.client;
    let pool = hub_pool(hub.url());
    let project = hub.project;
    let (root, parent, child, other) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    execution(db, root, None, project).await;
    execution(db, parent, Some(root), project).await;
    execution(db, child, Some(parent), project).await;
    execution(db, other, None, project).await;
    let invoking = step(db, child, "invoke-tool", "running").await;

    // The committed same-project lineage verifies into the whole unbound fact.
    let verified = verify_run_fact(&pool, &child.to_string(), invoking, &project.to_string())
        .await
        .expect("the hub read succeeds");
    assert_eq!(
        verified.as_ref().map(fields),
        Some((
            child.to_string(),
            Some(parent.to_string()),
            root.to_string(),
            project.to_string(),
            invoking,
            "invoke-tool".to_owned(),
        )),
        "the whole unbound fact"
    );
    let Some(fact) = verified else {
        unreachable!("the fact was just checked present");
    };

    // An unbound launch carries it through native dispatch and nested redispatch, intact.
    let launcher = LauncherScope::unbound().with_run_fact(fact.clone());
    assert_eq!(
        launcher.run_fact(),
        Some(&fact),
        "the launch holds the fact"
    );
    let scope = AuthorizedScope::new(
        EffectAuthority::daemon_owned(owned_authority(&child.to_string(), launcher)),
        Some(SESSION.into()),
        Some(project.to_string()),
        Some(project.to_string()),
    );
    let owned = match bind_daemon_owned(scope) {
        Ok(bound) => bound,
        Err(error) => panic!("daemon-owned execution must mint, got {error:?}"),
    };
    let before = seen(&fixture.seen).len();
    let named = json!({"note": other.to_string()});
    let direct = fixture
        .call(INNER, "record", named.clone(), owned.authority())
        .await;
    assert!(direct.is_ok(), "direct dispatch: {direct:?}");
    assert_eq!(
        carried_fact(&fixture, before + 1, "direct"),
        Some(fact.clone()),
        "native dispatch carries the fact"
    );
    let nested = fixture.call(OUTER, "relay", named, owned.authority()).await;
    assert!(
        matches!(&nested, Ok(value) if value.get("nested").is_some()),
        "nested dispatch: {nested:?}"
    );
    assert_eq!(
        carried_fact(&fixture, before + 2, "nested"),
        Some(fact.clone()),
        "redispatch keeps the fact"
    );

    // A bound launch, here bound with no user, carries the same fact through native dispatch.
    let bound_launcher = LauncherScope::bound(None).with_run_fact(fact.clone());
    assert_eq!(
        bound_launcher.run_fact(),
        Some(&fact),
        "the bound launch holds the fact"
    );
    let scope = AuthorizedScope::new(
        EffectAuthority::daemon_owned(owned_authority(&child.to_string(), bound_launcher)),
        Some(SESSION.into()),
        Some(project.to_string()),
        Some(project.to_string()),
    );
    let bound_owned = match bind_daemon_owned(scope) {
        Ok(bound) => bound,
        Err(error) => panic!("bound daemon-owned execution must mint, got {error:?}"),
    };
    let bound_call = fixture
        .call(INNER, "record", json!({}), bound_owned.authority())
        .await;
    assert!(bound_call.is_ok(), "bound dispatch: {bound_call:?}");
    assert_eq!(
        carried_fact(&fixture, before + 3, "bound"),
        Some(fact.clone()),
        "a bound launch carries the fact"
    );

    // No other state verifies. A missing ancestor cannot be committed: the parent column is a
    // foreign key.
    let completed = step(db, child, "completed-tool", "completed").await;
    let pending = step(db, child, "pending-tool", "pending").await;
    let elsewhere = step(db, other, "invoke-tool", "running").await;
    let (foreign_root, foreign_child) = (Uuid::new_v4(), Uuid::new_v4());
    execution(db, foreign_root, None, hub.other_project).await;
    execution(db, foreign_child, Some(foreign_root), project).await;
    let foreign_step = step(db, foreign_child, "invoke-tool", "running").await;
    let (cycle_a, cycle_b) = (Uuid::new_v4(), Uuid::new_v4());
    execution(db, cycle_a, None, project).await;
    execution(db, cycle_b, Some(cycle_a), project).await;
    db.execute(
        "UPDATE pipeline_executions SET parent_execution_id = $2 WHERE id = $1",
        &[&cycle_a, &cycle_b],
    )
    .await
    .expect("close the cycle");
    let cycle_step = step(db, cycle_b, "invoke-tool", "running").await;
    let project_text = project.to_string();
    for (case, run, step_row, scope_project) in [
        (
            "argument-named run",
            other.to_string(),
            invoking,
            project_text.clone(),
        ),
        (
            "another run's step",
            child.to_string(),
            elsewhere,
            project_text.clone(),
        ),
        (
            "missing step row",
            child.to_string(),
            invoking + 1_000_000,
            project_text.clone(),
        ),
        (
            "completed step",
            child.to_string(),
            completed,
            project_text.clone(),
        ),
        (
            "pending step",
            child.to_string(),
            pending,
            project_text.clone(),
        ),
        (
            "foreign project",
            child.to_string(),
            invoking,
            hub.other_project.to_string(),
        ),
        (
            "foreign ancestor",
            foreign_child.to_string(),
            foreign_step,
            project_text.clone(),
        ),
        (
            "cyclic lineage",
            cycle_b.to_string(),
            cycle_step,
            project_text.clone(),
        ),
        (
            "malformed run",
            "not-a-uuid".to_owned(),
            invoking,
            project_text.clone(),
        ),
        (
            "malformed project",
            child.to_string(),
            invoking,
            "not-a-uuid".to_owned(),
        ),
    ] {
        assert_eq!(
            verify_run_fact(&pool, &run, step_row, &scope_project)
                .await
                .expect("the hub read succeeds"),
            None,
            "{case}"
        );
    }

    // The depth limit counts the run and its ancestors: at the limit the lineage verifies,
    // one past it nothing does.
    for (length, verifies) in [
        (RUN_LINEAGE_DEPTH_LIMIT, true),
        (RUN_LINEAGE_DEPTH_LIMIT + 1, false),
    ] {
        let chain: Vec<Uuid> = (0..length).map(|_| Uuid::new_v4()).collect();
        let mut up = None;
        for id in &chain {
            execution(db, *id, up, project).await;
            up = Some(*id);
        }
        let deepest = chain[length - 1];
        let row = step(db, deepest, "invoke-tool", "running").await;
        let fact = verify_run_fact(&pool, &deepest.to_string(), row, &project_text)
            .await
            .expect("the hub read succeeds");
        assert_eq!(
            fact.as_ref()
                .map(|fact| fact.root_execution_id().to_owned()),
            verifies.then(|| chain[0].to_string()),
            "a lineage of {length} executions"
        );
    }

    // The fact never reaches the wire.
    let run = child.to_string();
    assert_eq!(
        wire_text(&run, LauncherScope::unbound().with_run_fact(fact.clone())),
        legacy_wire(&run, false),
        "unbound wire with the fact"
    );
    assert_eq!(
        wire_text(&run, LauncherScope::bound(None).with_run_fact(fact)),
        legacy_wire(&run, true),
        "bound-null wire with the fact"
    );
}

#[path = "tests/hook_session.rs"]
mod hook_session;
#[path = "tests/memory_scope.rs"]
mod memory_scope;
#[cfg(unix)]
#[path = "tests/nested_capture_scope.rs"]
mod nested_capture_scope;
#[path = "tests/nested_read_only.rs"]
mod nested_read_only;
#[path = "route_tests.rs"]
mod route;
