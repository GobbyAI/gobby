//! The cancel boundary at the call entry, for a caller with a bound session.
//!
//! A cancel namespace is the caller's verified bound session, which only an agent bearer
//! carries. Within one, an id the namespace does not know is tombstoned by a cancel, which
//! answers `{cancelled: true}`, and a call that meets the tombstone answers `CANCELLED`
//! without reaching any backend. No lookup crosses namespaces: another session's cancel of
//! a running call answers for its own namespace and tombstones only there. An admitted call
//! is never interrupted: a cancel while it runs answers `{cancelled: false}` and changes
//! nothing, and the call finishes. Its id is then Completed, so it is never admitted twice.
//! Tombstones and Completed markers live 600 seconds and share a bound of 4,096 per
//! namespace.
//!
//! The orderings run through the call entry on every backend a call reaches: a Native
//! fixture tool, and a Proxy and a Compare tool, both sent through a counting upstream.
//!
//! The call entry's Native leg answers as the `/mcp` call does after its dispatch: a call
//! Python's own argument check refuses runs no post-dispatch hook, and an
//! `INVALID_ARGUMENTS` result carrying a schema records the tool's schema lease for the
//! caller session after the hook. A call sent upstream records no lease at the gateway.
//!
//! At the front door, an agent bearer cancels in the namespace of the session its token is
//! bound to, presenting that session's identity headers; without them, or with another
//! session's, the front door refuses it before the route. For that bound caller a body
//! that breaks in transit answers 400 with FastAPI's body-parsing detail, and a body above
//! 4 MiB answers the MCP SDK's 413; neither leaves a tombstone or reaches the backend.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, REQUEST_REJECTED};
use gobby_core::family::{ConfigEpoch, Extensions as ContextExtensions};
use gobby_core::mcp::{
    ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::cancel::{
    CallEntry, EntryCall, PER_SCOPE, RETENTION, Refused, Registry, SWEEP_EVERY, Scope, Upstream,
};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PostDispatch, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::surface::{BODY_CAP, GatewayMount};
#[cfg(unix)]
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

#[cfg(unix)]
use crate::mcp_intercept::{stub_backend, take};
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// The synthetic server every fixture tool is registered on.
const SERVER: &str = "fixture-cancel";

/// The caller session reference every call names, and what it resolves to.
const CALLER_REF: &str = "#11";
const CALLER_SESSION: &str = "4c000000-0000-4000-8000-0000000000aa";
const CALLER_PROJECT: &str = "4c000000-0000-4000-8000-0000000000bb";

/// The fixture's tools, one per backend a call reaches.
const TOOLS: [&str; 3] = ["native_tool", "proxy_tool", "compare_tool"];

/// The bound sessions of two scoped callers.
const SESSION_A: &str = "4c000000-0000-4000-8000-00000000000a";
const SESSION_B: &str = "4c000000-0000-4000-8000-00000000000b";

fn session_a() -> Scope {
    Scope::new(SESSION_A)
}

fn session_b() -> Scope {
    Scope::new(SESSION_B)
}

/// A point a fixture stops at, once armed, until released.
#[derive(Default)]
struct Park {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl Park {
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Stops here when armed, after signalling that it was reached.
    async fn pass(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }

    /// Whether the fixture reached this point within five seconds.
    async fn reached(&self) -> bool {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .is_ok()
    }

    fn open(&self) {
        self.release.notify_one();
    }
}

/// What a fixture's backends and resolver share.
#[derive(Default)]
struct Shared {
    resolve: Park,
    native: Park,
    upstream: Park,
    dispatched: AtomicUsize,
    sent: AtomicUsize,
    /// Each post-dispatch hook call and each lease append, in the order they happened.
    after: Mutex<Vec<String>>,
}

impl Shared {
    fn note(&self, entry: String) {
        self.after
            .lock()
            .expect("the after-dispatch log")
            .push(entry);
    }

    fn take_after(&self) -> Vec<String> {
        std::mem::take(&mut *self.after.lock().expect("the after-dispatch log"))
    }
}

/// The fixture's tools that only the call entry's Native leg reaches, beside [`TOOLS`]:
/// `ranged_tool` takes two required integers, `refusing_tool` refuses its arguments, and
/// `scoped_tool` requires a session and a project argument and answers with them.
const NATIVE_ONLY_TOOLS: [&str; 3] = ["ranged_tool", "refusing_tool", "scoped_tool"];

/// The input of `scoped_tool`.
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ScopedArguments {
    session_id: String,
    project_id: String,
}

/// The fixture family: `native_tool` answers after passing the native park; the Proxy and
/// Compare tools are registered so the table names them, and are never dispatched here.
struct FixtureFamily {
    shared: Arc<Shared>,
}

impl ToolFamily for FixtureFamily {
    fn server(&self) -> ToolServer {
        let shared = Arc::clone(&self.shared);
        let native = ToolDefinition::new(
            "native_tool",
            "Fixture tool",
            move |_ctx: ToolContext, _arguments: Value| {
                let shared = Arc::clone(&shared);
                async move {
                    shared.dispatched.fetch_add(1, Ordering::SeqCst);
                    shared.native.pass().await;
                    Ok(json!({"success": true, "via": "native"}))
                }
            },
        );
        let unreached = |name: &'static str| {
            ToolDefinition::new(
                name,
                "Fixture tool",
                |_ctx: ToolContext, _arguments: Value| async {
                    Ok(json!({"success": true, "via": "registry"}))
                },
            )
        };
        let ranged = {
            let shared = Arc::clone(&self.shared);
            ToolDefinition::new(
                "ranged_tool",
                "Fixture tool",
                move |_ctx: ToolContext, _range: std::ops::Range<i64>| {
                    shared.dispatched.fetch_add(1, Ordering::SeqCst);
                    async { Ok(json!({"success": true, "via": "native"})) }
                },
            )
        };
        let refusing = {
            let shared = Arc::clone(&self.shared);
            ToolDefinition::new(
                "refusing_tool",
                "Fixture tool",
                move |_ctx: ToolContext, _arguments: Value| {
                    let shared = Arc::clone(&shared);
                    async move {
                        shared.dispatched.fetch_add(1, Ordering::SeqCst);
                        shared.native.pass().await;
                        Err(ToolError::InvalidArguments(
                            "fixture refuses its arguments".into(),
                        ))
                    }
                },
            )
        };
        let scoped = {
            let shared = Arc::clone(&self.shared);
            ToolDefinition::new(
                "scoped_tool",
                "Fixture tool",
                move |_ctx: ToolContext, scoped: ScopedArguments| {
                    shared.dispatched.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Ok(json!({
                            "success": true,
                            "session_id": scoped.session_id,
                            "project_id": scoped.project_id,
                        }))
                    }
                },
            )
        };
        ToolServer::new(
            SERVER,
            "Fixture cancel server",
            vec![
                native,
                unreached("proxy_tool"),
                unreached("compare_tool"),
                ranged,
                refusing,
                scoped,
            ],
        )
    }
}

/// A post-dispatch hook that notes the tool of every call it sees.
struct NotingHook {
    shared: Arc<Shared>,
}

impl PostDispatch for NotingHook {
    fn after<'a>(
        &'a self,
        _ctx: &'a CallContext,
        call: &'a CanonicalCall,
        _result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.shared.note(format!("hook {}", call.tool)) })
    }
}

/// A lease store that notes every append.
struct NotingStore {
    shared: Arc<Shared>,
}

impl LeaseStore for NotingStore {
    fn append<'a>(
        &'a self,
        session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.shared.note(format!("lease {session_id} {entry}"));
            Ok(())
        })
    }
}

/// A policy that allows every call.
struct AllowAll;

impl PreDispatch for AllowAll {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

/// Resolves [`CALLER_REF`] to the fixture caller after passing the resolve park.
struct FixtureSessions {
    shared: Arc<Shared>,
}

impl CallerSessions for FixtureSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            self.shared.resolve.pass().await;
            (reference == CALLER_REF)
                .then(|| CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.into())))
        })
    }
}

/// An upstream that counts each send, passes the upstream park, and answers; a call whose
/// arguments carry `invalid: true` is answered with an argument refusal carrying a schema.
struct CountingUpstream {
    shared: Arc<Shared>,
}

impl Upstream for CountingUpstream {
    fn send<'a>(
        &'a self,
        _inbound: &'a Parts,
        _context: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        Box::pin(async move {
            self.shared.sent.fetch_add(1, Ordering::SeqCst);
            self.shared.upstream.pass().await;
            if call.arguments.get("invalid") == Some(&Value::Bool(true)) {
                return upstream_refusal(&call.tool);
            }
            json!({"success": true, "via": "upstream", "tool": call.tool})
        })
    }
}

/// The argument refusal the upstream answers for `tool`, carrying a schema.
fn upstream_refusal(tool: &str) -> Value {
    json!({
        "success": false,
        "error": "upstream refuses the arguments",
        "error_code": "INVALID_ARGUMENTS",
        "server_name": SERVER,
        "tool_name": tool,
        "schema": {"type": "object"},
    })
}

/// One call entry over the fixture backends, with its registry.
struct Fixture {
    entry: CallEntry,
    registry: Arc<Registry>,
    shared: Arc<Shared>,
}

fn backend_of(tool: &str) -> Backend {
    match tool {
        "proxy_tool" => Backend::Proxy,
        "compare_tool" => Backend::Compare,
        _ => Backend::Native,
    }
}

impl Fixture {
    fn new() -> Arc<Self> {
        Self::over(Arc::new(Registry::new()))
    }

    /// A fixture whose call entry admits every call in `cancel`.
    fn over(cancel: Arc<Registry>) -> Arc<Self> {
        let shared = Arc::new(Shared::default());
        let registry = ToolRegistry::new(vec![Box::new(FixtureFamily {
            shared: Arc::clone(&shared),
        })])
        .expect("the fixture family composes");
        let entries: Vec<(ToolKey, Backend)> = TOOLS
            .iter()
            .chain(NATIVE_ONLY_TOOLS.iter())
            .map(|tool| (ToolKey::new(SERVER, *tool), backend_of(tool)))
            .collect();
        let table = BackendTable::new(entries, Some(Arc::new(AllowAll) as Arc<dyn PreDispatch>))
            .expect("Native entries with a bound policy build");
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(FixtureSessions {
                shared: Arc::clone(&shared),
            }),
        )
        .with_post_dispatch(Arc::new(NotingHook {
            shared: Arc::clone(&shared),
        }))
        .with_leases(Arc::new(Leases::new(Arc::new(NotingStore {
            shared: Arc::clone(&shared),
        }))));
        let entry = CallEntry::new(
            Arc::new(tools),
            Arc::clone(&cancel),
            Arc::new(CountingUpstream {
                shared: Arc::clone(&shared),
            }),
        );
        Arc::new(Self {
            entry,
            registry: cancel,
            shared,
        })
    }

    /// The park the backend of `tool` passes.
    fn backend_park(&self, tool: &str) -> &Park {
        match backend_of(tool) {
            Backend::Native => &self.shared.native,
            _ => &self.shared.upstream,
        }
    }

    /// Calls `tool` in `scope` with `call_id` through the call entry, with any failure's
    /// message text read as [`MESSAGE`].
    async fn call(&self, scope: &Scope, call_id: &str, tool: &str) -> Option<Value> {
        self.call_with(scope, call_id, tool, json!({})).await
    }

    /// Calls `tool` with `arguments` in `scope` with `call_id` through the call entry, with
    /// any failure's message text read as [`MESSAGE`].
    async fn call_with(
        &self,
        scope: &Scope,
        call_id: &str,
        tool: &str,
        arguments: Value,
    ) -> Option<Value> {
        let (inbound, ()) = Request::new(()).into_parts();
        let arguments = match arguments {
            Value::Object(arguments) => arguments,
            _ => Map::new(),
        };
        let result = self
            .entry
            .call(EntryCall {
                inbound: &inbound,
                scope: Some(scope),
                call_id: Some(call_id),
                session_ref: CALLER_REF,
                project: None,
                call: CanonicalCall {
                    server: SERVER.into(),
                    tool: tool.into(),
                    arguments,
                },
            })
            .await;
        result.map(with_any_message)
    }

    /// Calls `tool` in `scope` with `call_id` on its own task.
    fn spawn(
        self: &Arc<Self>,
        scope: Scope,
        call_id: &'static str,
        tool: &'static str,
    ) -> tokio::task::JoinHandle<Option<Value>> {
        let fixture = Arc::clone(self);
        tokio::spawn(async move { fixture.call(&scope, call_id, tool).await })
    }

    /// How many calls reached a backend: Native dispatches plus upstream sends.
    fn downstream(&self) -> usize {
        self.shared.dispatched.load(Ordering::SeqCst) + self.shared.sent.load(Ordering::SeqCst)
    }

    /// Admits `call_id` in `scope` and retires it at once.
    fn admit(&self, scope: &Scope, call_id: &str) -> Result<(), Refused> {
        self.registry.admit(Some(scope), Some(call_id)).map(drop)
    }
}

/// The result each fixture backend answers for `tool`. A Native result loses its top-level
/// `success: true`, as Python's call path drops it from every internal tool result; an
/// upstream result is Python's own answer and passes through as sent.
fn success(tool: &str) -> Value {
    match backend_of(tool) {
        Backend::Native => json!({"via": "native"}),
        _ => json!({"success": true, "via": "upstream", "tool": tool}),
    }
}

/// What a failure's message reads as: its wording is not part of the contract, only that
/// it is a non-empty string.
const MESSAGE: &str = "<any non-empty message>";

/// `result` with its `error` replaced by [`MESSAGE`] when that is a non-empty string.
fn with_any_message(mut result: Value) -> Value {
    if let Some(error) = result
        .get_mut("error")
        .filter(|error| error.as_str().is_some_and(|text| !text.is_empty()))
    {
        *error = json!(MESSAGE);
    }
    result
}

/// The ordinary failure payload of a call to `tool` that met its tombstone.
fn cancelled(tool: &str) -> Value {
    json!({
        "success": false,
        "error": MESSAGE,
        "error_code": "CANCELLED",
        "server_name": SERVER,
        "tool_name": tool,
        "fallback_suggestions": [],
    })
}

/// The ordinary failure payload of a call to `tool` whose id is Running or Completed.
fn duplicate(tool: &str) -> Value {
    json!({
        "success": false,
        "error": MESSAGE,
        "error_code": "DUPLICATE_CALL_ID",
        "server_name": SERVER,
        "tool_name": tool,
        "fallback_suggestions": [],
    })
}

fn agent_claims(session_id: &str) -> AgentClaims {
    AgentClaims {
        kind: "session".into(),
        session_id: session_id.into(),
        project_id: CALLER_PROJECT.into(),
        machine_id: "machine-1".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}

#[test]
fn only_an_agent_bearer_carries_a_cancel_namespace() {
    let admitted = Admission::Admitted;
    let rows = [
        (
            "agent bearer",
            Some(admitted(Caller::Agent(agent_claims(CALLER_SESSION)))),
        ),
        (
            "api key",
            Some(admitted(Caller::ApiKey {
                user_id: "user-1".into(),
                machine_id: "machine-1".into(),
                key_id: "key-1".into(),
            })),
        ),
        ("break-glass", Some(admitted(Caller::BreakGlass))),
        (
            "class A cookie",
            Some(admitted(Caller::Browser {
                user_id: "user-1".into(),
            })),
        ),
        (
            "class B cookie bound to a session",
            Some(admitted(Caller::BrowserConfined(Confinement {
                user_id: "user-1".into(),
                project_id: CALLER_PROJECT.into(),
                session_id: Some(CALLER_SESSION.into()),
                run_id: None,
                expires_at: i64::MAX,
            }))),
        ),
        ("unauthenticated", Some(Admission::Unauthenticated)),
        ("no admission", None),
    ];
    let observed: Vec<_> = rows
        .iter()
        .map(|(label, admission)| (*label, Scope::of(admission.as_ref())))
        .collect();
    let expected: Vec<_> = rows
        .iter()
        .map(|(label, _)| {
            let scope = (*label == "agent bearer").then(|| Scope::new(CALLER_SESSION));
            (*label, scope)
        })
        .collect();
    assert_eq!(observed, expected);
}

#[tokio::test(start_paused = true)]
async fn a_tombstone_refuses_its_id_for_600_seconds_in_its_own_namespace() {
    let registry = Arc::new(Registry::new());
    let admit = |scope: &Scope, id: &str| registry.admit(Some(scope), Some(id)).map(drop);
    let answers = (
        registry.cancel(&session_a(), "early"),
        registry.cancel(&session_a(), "late"),
    );
    let other_namespace = admit(&session_b(), "early");
    tokio::time::advance(RETENTION - Duration::from_secs(1)).await;
    let before_expiry = admit(&session_a(), "early");
    tokio::time::advance(Duration::from_secs(1)).await;
    let at_expiry = admit(&session_a(), "late");
    assert_eq!(
        (answers, other_namespace, before_expiry, at_expiry),
        ((true, true), Ok(()), Err(Refused::Cancelled), Ok(()))
    );
}

#[test]
fn a_namespace_keeps_4096_entries_and_evicts_the_oldest_first() {
    let registry = Arc::new(Registry::new());
    let admit = |scope: &Scope, id: &str| registry.admit(Some(scope), Some(id)).map(drop);
    // Tombstones alone: the first of PER_SCOPE + 1 is evicted.
    for n in 0..=PER_SCOPE {
        registry.cancel(&session_a(), &format!("t{n}"));
    }
    let tombstones = (
        admit(&session_a(), "t1"),
        admit(&session_a(), &format!("t{PER_SCOPE}")),
        admit(&session_a(), "t0"),
    );
    // A Completed marker shares the bound with tombstones.
    admit(&session_b(), "done").ok();
    for n in 1..PER_SCOPE {
        registry.cancel(&session_b(), &format!("t{n}"));
    }
    let at_bound = admit(&session_b(), "done");
    registry.cancel(&session_b(), &format!("t{PER_SCOPE}"));
    let past_bound = (admit(&session_b(), "t1"), admit(&session_b(), "done"));
    assert_eq!(
        (tombstones, at_bound, past_bound),
        (
            (Err(Refused::Cancelled), Err(Refused::Cancelled), Ok(())),
            Err(Refused::DuplicateCallId),
            (Err(Refused::Cancelled), Ok(())),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn unknown_id_cancels_past_the_bound_keep_4096_and_expire_at_600_seconds() {
    const PAST: usize = 64;
    let registry = Arc::new(Registry::new());
    let sweeper = tokio::spawn(Arc::clone(&registry).sweeper());
    let admit = |n: usize| {
        registry
            .admit(Some(&session_a()), Some(&format!("u{n}")))
            .map(drop)
    };
    let answers: Vec<bool> = (0..PER_SCOPE + PAST)
        .map(|n| registry.cancel(&session_a(), &format!("u{n}")))
        .collect();
    let every_answer_true = answers.iter().all(|answer| *answer);
    let held = (
        registry.held(&session_a()),
        registry.held(&session_b()),
        registry.buckets(),
    );
    // The survivors first: an admitted evicted id leaves a Completed marker, which would
    // evict the oldest survivor.
    let kept = (admit(PAST), admit(PER_SCOPE + PAST - 1));
    let evicted = (admit(PAST - 1), admit(0));
    tokio::time::advance(RETENTION - Duration::from_secs(1)).await;
    let before_expiry = admit(PER_SCOPE + PAST - 2);
    tokio::time::advance(Duration::from_secs(1)).await;
    let at_expiry = registry.held(&session_a());
    tokio::time::advance(SWEEP_EVERY).await;
    // Lets the sweeper run the ticks that came due.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let reaped = registry.buckets();
    sweeper.abort();
    assert_eq!(
        (
            every_answer_true,
            held,
            kept,
            evicted,
            before_expiry,
            at_expiry,
            reaped
        ),
        (
            true,
            (PER_SCOPE, 0, 1),
            (Err(Refused::Cancelled), Err(Refused::Cancelled)),
            (Ok(()), Ok(())),
            Err(Refused::Cancelled),
            0,
            0,
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_completed_id_is_a_duplicate_and_a_late_cancel_leaves_no_tombstone() {
    let registry = Arc::new(Registry::new());
    let admit = |id: &str| registry.admit(Some(&session_a()), Some(id)).map(drop);
    let first = admit("call-1");
    tokio::time::advance(RETENTION / 2).await;
    let late = registry.cancel(&session_a(), "call-1");
    let reused = admit("call-1");
    // Past the Completed marker's life but inside a tombstone's from the late cancel.
    tokio::time::advance(RETENTION / 2 + Duration::from_secs(1)).await;
    let after = admit("call-1");
    assert_eq!(
        (first, late, reused, after),
        (Ok(()), false, Err(Refused::DuplicateCallId), Ok(()))
    );
}

#[tokio::test(start_paused = true)]
async fn a_running_id_is_a_duplicate_and_its_cancel_changes_nothing() {
    let registry = Arc::new(Registry::new());
    let admit = |id: &str| registry.admit(Some(&session_a()), Some(id)).map(drop);
    let running = registry.admit(Some(&session_a()), Some("call-1"));
    let admitted = running.is_ok();
    let second = admit("call-1");
    let cancel = registry.cancel(&session_a(), "call-1");
    // A Running id never expires while its call runs.
    tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
    let still_running = admit("call-1");
    drop(running);
    let completed = admit("call-1");
    assert_eq!(
        (admitted, second, cancel, still_running, completed),
        (
            true,
            Err(Refused::DuplicateCallId),
            false,
            Err(Refused::DuplicateCallId),
            Err(Refused::DuplicateCallId),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn an_emptied_namespace_is_reaped_by_the_sweep() {
    let registry = Arc::new(Registry::new());
    let sweeper = tokio::spawn(Arc::clone(&registry).sweeper());
    registry.cancel(&session_a(), "call-1");
    registry
        .admit(Some(&session_b()), Some("call-2"))
        .map(drop)
        .ok();
    let held = registry.buckets();
    tokio::time::advance(RETENTION + SWEEP_EVERY).await;
    // Lets the sweeper run the ticks that came due.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let reaped = registry.buckets();
    sweeper.abort();
    assert_eq!((held, reaped), (2, 0));
}

#[test]
fn a_call_with_no_namespace_or_no_id_is_admitted_unregistered() {
    let registry = Arc::new(Registry::new());
    let tombstoned = registry.cancel(&session_a(), "call-1");
    let unscoped = [
        registry.admit(None, Some("call-1")).map(drop),
        registry.admit(None, Some("call-1")).map(drop),
        registry.admit(Some(&session_a()), None).map(drop),
        registry.admit(Some(&session_a()), None).map(drop),
    ];
    let scoped = registry.admit(Some(&session_a()), Some("call-1")).map(drop);
    assert_eq!(
        (tombstoned, unscoped, scoped),
        (true, [Ok(()); 4], Err(Refused::Cancelled))
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancel_before_the_call_answers_cancelled_and_reaches_no_backend() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for tool in TOOLS {
        let fixture = Fixture::new();
        let answer = fixture.registry.cancel(&session_a(), "call-1");
        let result = fixture.call(&session_a(), "call-1", tool).await;
        observed.push((tool, answer, result, fixture.downstream()));
        expected.push((tool, true, Some(cancelled(tool)), 0));
    }
    assert_eq!(observed, expected);
}

#[tokio::test(start_paused = true)]
async fn a_cancel_while_the_context_resolves_answers_cancelled_and_reaches_no_backend() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for tool in TOOLS {
        let fixture = Fixture::new();
        fixture.shared.resolve.arm();
        let call = fixture.spawn(session_a(), "call-1", tool);
        let resolving = fixture.shared.resolve.reached().await;
        let answer = fixture.registry.cancel(&session_a(), "call-1");
        fixture.shared.resolve.open();
        let result = call.await.ok().flatten();
        observed.push((tool, resolving, answer, result, fixture.downstream()));
        expected.push((tool, true, true, Some(cancelled(tool)), 0));
    }
    assert_eq!(observed, expected);
}

#[tokio::test(start_paused = true)]
async fn a_running_call_finishes_and_a_late_or_duplicate_cancel_changes_nothing() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for tool in TOOLS {
        let fixture = Fixture::new();
        let park = fixture.backend_park(tool);
        park.arm();
        let call = fixture.spawn(session_a(), "call-1", tool);
        let running = park.reached().await;
        let cancels = [
            fixture.registry.cancel(&session_a(), "call-1"),
            fixture.registry.cancel(&session_a(), "call-1"),
        ];
        let while_running = fixture.call(&session_a(), "call-1", tool).await;
        park.open();
        let result = call.await.ok().flatten();
        let late = fixture.registry.cancel(&session_a(), "call-1");
        let reused = fixture.call(&session_a(), "call-1", tool).await;
        observed.push((
            tool,
            running,
            cancels,
            while_running,
            result,
            late,
            reused,
            fixture.downstream(),
        ));
        expected.push((
            tool,
            true,
            [false, false],
            Some(duplicate(tool)),
            Some(success(tool)),
            false,
            Some(duplicate(tool)),
            1,
        ));
    }
    assert_eq!(observed, expected);
}

#[tokio::test(start_paused = true)]
async fn another_sessions_cancel_leaves_the_call_running_and_tombstones_its_own_namespace() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for tool in TOOLS {
        let fixture = Fixture::new();
        let park = fixture.backend_park(tool);
        park.arm();
        let call = fixture.spawn(session_a(), "call-1", tool);
        let running = park.reached().await;
        let other = fixture.registry.cancel(&session_b(), "call-1");
        park.open();
        let result = call.await.ok().flatten();
        // The id is Completed in its own namespace, not tombstoned there.
        let in_own = fixture.admit(&session_a(), "call-1");
        let in_other = fixture.call(&session_b(), "call-1", tool).await;
        observed.push((
            tool,
            running,
            other,
            result,
            in_own,
            in_other,
            fixture.downstream(),
        ));
        expected.push((
            tool,
            true,
            true,
            Some(success(tool)),
            Err(Refused::DuplicateCallId),
            Some(cancelled(tool)),
            1,
        ));
    }
    assert_eq!(observed, expected);
}

/// A call whose request goes away is never re-run under its id. A Native call runs on to
/// its end, its post-dispatch hook and lease included; a call sent upstream ends with its
/// request. Either way its id is Completed after that.
#[tokio::test(start_paused = true)]
async fn a_dropped_call_leaves_a_completed_marker_and_no_running_registration() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    let rows = [
        ("native_tool", vec!["hook native_tool".to_owned()]),
        (
            "refusing_tool",
            vec![
                "hook refusing_tool".to_owned(),
                format!("lease {CALLER_SESSION} {SERVER}:refusing_tool"),
            ],
        ),
        ("proxy_tool", Vec::new()),
        ("compare_tool", Vec::new()),
    ];
    for (tool, completed_steps) in rows {
        let still_running = if completed_steps.is_empty() {
            Ok(())
        } else {
            Err(Refused::DuplicateCallId)
        };
        let fixture = Fixture::new();
        let park = fixture.backend_park(tool);
        park.arm();
        let call = fixture.spawn(session_a(), "call-1", tool);
        let running = park.reached().await;
        call.abort();
        let dropped = call.await.is_err_and(|error| error.is_cancelled());
        let cancel = fixture.registry.cancel(&session_a(), "call-1");
        let duplicate = fixture.admit(&session_a(), "call-1");
        // A Completed marker is gone by now; only a Running id still refuses.
        tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
        let past_retention = fixture.admit(&session_a(), "call-1");
        park.open();
        // The clock is paused, so this ends once every other task has run as far as it can.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let after = fixture.shared.take_after();
        let completed = fixture.admit(&session_a(), "call-1");
        tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
        let expired = fixture.admit(&session_a(), "call-1");
        observed.push((
            (tool, running, dropped, cancel),
            (duplicate, past_retention, after, completed, expired),
        ));
        expected.push((
            (tool, true, true, false),
            (
                Err(Refused::DuplicateCallId),
                still_running,
                completed_steps,
                Err(Refused::DuplicateCallId),
                Ok(()),
            ),
        ));
    }
    assert_eq!(observed, expected);
}

/// Python's after-tool step runs only inside the dispatch (tool_execution.py:570-626), so a
/// call its own argument check refuses before the dispatch (tool_execution.py:520-543) runs
/// it zero times, and so does a call that meets its tombstone. A dispatched call runs it
/// once. The check's refusal still carries the tool's schema, so call_tool's latch records
/// its schema lease (tool_execution.py:222-234) with no hook before it.
#[tokio::test(start_paused = true)]
async fn a_call_entry_refusal_before_the_dispatch_runs_no_post_dispatch_hook() {
    let fixture = Fixture::new();
    fixture.registry.cancel(&session_a(), "stoned");
    let lease = format!("lease {CALLER_SESSION} {SERVER}:ranged_tool");
    let rows = [
        (
            "a missing required property",
            "call-1",
            json!({"start": 1}),
            vec![lease.clone()],
        ),
        (
            "a property outside the schema",
            "call-2",
            json!({"start": 1, "end": 2, "step": 3}),
            vec![lease],
        ),
        (
            "a tombstoned id",
            "stoned",
            json!({"start": 1, "end": 2}),
            vec![],
        ),
        (
            "a dispatched call",
            "call-3",
            json!({"start": 1, "end": 2}),
            vec!["hook ranged_tool".to_owned()],
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, call_id, arguments, hooked) in rows {
        fixture
            .call_with(&session_a(), call_id, "ranged_tool", arguments)
            .await;
        observed.push((label, fixture.shared.take_after()));
        expected.push((label, hooked));
    }
    assert_eq!(observed, expected);
}

/// The call entry's Native leg latches the schema lease of a result that is
/// `INVALID_ARGUMENTS` and carries a schema, as the `/mcp` call does: once, for the resolved
/// caller session, keyed `<server>:<tool>`, after the post-dispatch hook
/// (tool_execution.py:222-234). A call sent upstream records no lease at the gateway, even
/// when its answer is such a refusal.
#[tokio::test(start_paused = true)]
async fn a_native_argument_refusal_with_a_schema_latches_its_lease_after_the_hook() {
    let fixture = Fixture::new();
    let native = fixture
        .call_with(&session_a(), "call-1", "refusing_tool", json!({}))
        .await;
    let native_shape = native.as_ref().map(|result| {
        (
            result["error_code"].clone(),
            result.get("schema").is_some_and(Value::is_object),
        )
    });
    let native_after = fixture.shared.take_after();
    let upstream = fixture
        .call_with(
            &session_a(),
            "call-2",
            "proxy_tool",
            json!({"invalid": true}),
        )
        .await;
    let upstream_after = fixture.shared.take_after();
    assert_eq!(
        (native_shape, native_after, upstream, upstream_after),
        (
            Some((json!("INVALID_ARGUMENTS"), true)),
            vec![
                "hook refusing_tool".to_owned(),
                format!("lease {CALLER_SESSION} {SERVER}:refusing_tool"),
            ],
            Some(with_any_message(upstream_refusal("proxy_tool"))),
            Vec::<String>::new(),
        )
    );
}

/// The call entry's Native leg fills a required `session_id` or `project_id` the arguments
/// lack with the caller's resolved session and project, as Python does before its argument
/// check (tool_execution.py:508-514, :143-164); arguments that name them keep their own.
#[tokio::test(start_paused = true)]
async fn a_call_entry_tool_requiring_session_and_project_arguments_receives_the_callers() {
    let fixture = Fixture::new();
    let rows = [
        (
            "neither named",
            "call-1",
            json!({}),
            (CALLER_SESSION, CALLER_PROJECT),
        ),
        (
            "both named",
            "call-2",
            json!({"session_id": "named-session", "project_id": "named-project"}),
            ("named-session", "named-project"),
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, call_id, arguments, (session, project)) in rows {
        let result = fixture
            .call_with(&session_a(), call_id, "scoped_tool", arguments)
            .await;
        observed.push((label, result));
        expected.push((
            label,
            Some(json!({"session_id": session, "project_id": project})),
        ));
    }
    assert_eq!(
        (observed, fixture.shared.dispatched.load(Ordering::SeqCst)),
        (expected, 2),
        "the tool receives the caller's session and project only where the call names none"
    );
}

// The cancel route at the front door.

/// The key the door's agent bearers are signed with.
#[cfg(unix)]
const DOOR_SIGNING_KEY: [u8; 32] = [11; 32];

/// The project the door's agent bearers are bound to.
#[cfg(unix)]
const DOOR_PROJECT: &str = "4c000000-0000-4000-8000-0000000000cc";

/// Hub state under which every agent capability is live and no session reference
/// resolves.
#[cfg(unix)]
struct EveryAgentLive;

#[cfg(unix)]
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

/// A live session bearer bound to `session_id`, signed with [`DOOR_SIGNING_KEY`].
#[cfg(unix)]
fn session_bearer(session_id: &str) -> String {
    let token = mint_agent_token(
        &DOOR_SIGNING_KEY,
        &AgentTokenClaims {
            session_id,
            project_id: DOOR_PROJECT,
            machine_id: "4c000000-0000-4000-8000-0000000000dd",
            iat: 1_700_000_000,
            exp: 4_000_000_000,
            agent_run_id: None,
            managed_execution_id: None,
            kind: Some("session"),
        },
    );
    format!("Bearer {token}")
}

/// The status, content type and body bytes of one answer, and how many requests reached
/// the backend for it.
#[cfg(unix)]
type DoorAnswer = (u16, Option<String>, String, usize);

/// The requests that reached the stub backend.
#[cfg(unix)]
type Relays = crate::mcp_intercept::Shared<Vec<crate::mcp_intercept::Relayed>>;

/// A front door on the native mount whose family context holds a native runtime, with that
/// runtime's cancel registry and the stub backend's relays. The temporary gobby home holds
/// the agent bearers' signing key while the door is in use.
#[cfg(unix)]
struct CancelDoor {
    _home: tempfile::TempDir,
    door: FrontDoor,
    registry: Arc<Registry>,
    relayed: Relays,
}

#[cfg(unix)]
async fn cancel_door() -> CancelDoor {
    let home = tempfile::tempdir().expect("a temporary gobby home");
    write_capability_signing_key(home.path(), &DOOR_SIGNING_KEY).expect("write the signing key");
    let (backend, relayed) = stub_backend(Arc::new(Mutex::new(200))).await;
    let context = Arc::new(
        ContextHandles::new(None, ConfigEpoch::unpublished())
            .install(
                ContextExtensions::new(),
                GatewayMount::Native,
                no_node_name(),
            )
            .await,
    );
    let registry = context
        .extension::<NativeRuntime>()
        .and_then(|runtime| runtime.cancel().cloned())
        .expect("the native runtime holds a cancel registry");
    let state = FrontDoorState {
        context: Arc::clone(&context),
        ..FrontDoorState::new(
            backend,
            BackendState::Down,
            Arc::new(
                AuthState::new("boot-secret".into(), None, PathBuf::new()).expect("auth state"),
            ),
        )
    }
    .with_credential_home(home.path().to_owned())
    .with_agent_authority(Arc::new(EveryAgentLive));
    let table = RouteTable::new(
        &GatewayMount::Native.families(FAMILIES),
        &BTreeMap::new(),
        &state,
    );
    CancelDoor {
        _home: home,
        door: FrontDoor::new(state, table),
        registry,
        relayed,
    }
}

/// The identity headers of an agent bearer bound to [`SESSION_A`].
#[cfg(unix)]
fn bound_session_a(bearer: &str) -> [(&str, &str); 3] {
    [
        ("authorization", bearer),
        ("x-gobby-project-id", DOOR_PROJECT),
        ("x-gobby-session-id", SESSION_A),
    ]
}

#[cfg(unix)]
async fn post_cancel(
    door: &FrontDoor,
    relayed: &Relays,
    pairs: &[(&str, &str)],
    call_id: &str,
) -> DoorAnswer {
    let body = json!({"call_id": call_id}).to_string();
    let length = body.len();
    post_cancel_body(door, relayed, pairs, Body::from(body), Some(length)).await
}

/// Posts `body` to the cancel route with `pairs` as extra headers, declaring `length` as its
/// `content-length` when one is given.
#[cfg(unix)]
async fn post_cancel_body(
    door: &FrontDoor,
    relayed: &Relays,
    pairs: &[(&str, &str)],
    body: Body,
    length: Option<usize>,
) -> DoorAnswer {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("127.0.0.1:60887"));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    if let Some(length) = length {
        headers.insert("content-length", HeaderValue::from(length));
    }
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/api/mcp/tools/cancel")
        .body(body)
        .expect("a request");
    *request.headers_mut() = headers;
    let peer: SocketAddr = "127.0.0.1:4000".parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the answer body")
        .to_bytes();
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
        take(relayed).len(),
    )
}

/// On the native mount an agent bearer that presents its bound session's identity headers
/// is admitted to the cancel route, and its cancel lands in that session's namespace only:
/// a later call with that id in that session answers `CANCELLED` and reaches no backend,
/// and the same id in another session runs. With no session header, or with another
/// session's, the front door refuses the bearer before the route with Python's identity
/// refusal (auth_service.py:185-233, :654-674), and no tombstone is left.
#[tokio::test]
#[cfg(unix)]
async fn an_agent_bearer_cancels_only_in_its_bound_sessions_namespace_at_the_door() {
    let CancelDoor {
        _home,
        door,
        registry,
        relayed,
    } = cancel_door().await;
    let bearer = session_bearer(SESSION_A);
    let refusals = [
        vec![
            ("authorization", bearer.as_str()),
            ("x-gobby-project-id", DOOR_PROJECT),
        ],
        vec![
            ("authorization", bearer.as_str()),
            ("x-gobby-project-id", DOOR_PROJECT),
            ("x-gobby-session-id", SESSION_B),
        ],
    ];
    let mut refused = Vec::new();
    for pairs in &refusals {
        refused.push(post_cancel(&door, &relayed, pairs, "door-call").await);
    }
    let held_after_refusals = (registry.held(&session_a()), registry.buckets());
    let admitted = post_cancel(&door, &relayed, &bound_session_a(&bearer), "door-call").await;
    let fixture = Fixture::over(Arc::clone(&registry));
    let in_own = fixture.call(&session_a(), "door-call", "native_tool").await;
    let own_downstream = fixture.downstream();
    let in_other = fixture.call(&session_b(), "door-call", "native_tool").await;
    let identity_mismatch = (
        401,
        Some("application/json".to_owned()),
        json!({"error": REQUEST_REJECTED, "code": "identity_mismatch"}).to_string(),
        0,
    );
    assert_eq!(
        (
            refused,
            held_after_refusals,
            admitted,
            (in_own, own_downstream),
            (in_other, fixture.downstream()),
        ),
        (
            vec![identity_mismatch.clone(), identity_mismatch],
            (0, 0),
            (
                200,
                Some("application/json".to_owned()),
                r#"{"cancelled":true}"#.to_owned(),
                0
            ),
            (Some(cancelled("native_tool")), 0),
            (Some(success("native_tool")), 1),
        )
    );
}

/// A cancel body that starts to arrive and then breaks before it ends, sent chunked.
#[cfg(unix)]
fn broken_cancel_body(call_id: &str) -> Body {
    let frames = [
        Ok(Frame::data(bytes::Bytes::from(format!(
            "{{\"call_id\":\"{call_id}\""
        )))),
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "the client went away",
        )),
    ];
    Body::new(StreamBody::new(futures_util::stream::iter(frames)))
}

/// A cancel body naming `call_id` and padded to one byte above [`BODY_CAP`].
#[cfg(unix)]
fn oversize_cancel_body(call_id: &str) -> Vec<u8> {
    let head = format!("{{\"call_id\":\"{call_id}\",\"pad\":\"");
    let tail = "\"}";
    let pad = BODY_CAP + 1 - head.len() - tail.len();
    let mut body = head.into_bytes();
    body.resize(body.len() + pad, b'a');
    body.extend_from_slice(tail.as_bytes());
    body
}

/// For a bound caller on the native mount, a cancel body that breaks in transit answers
/// 400 with the detail FastAPI gives when a request body cannot be read
/// (fastapi/routing.py:445-449), as a JSON answer. Nothing is cancelled: no tombstone is
/// left, a later call with that id runs, and no request reaches the backend.
#[tokio::test]
#[cfg(unix)]
async fn a_cancel_body_broken_in_transit_answers_400_and_cancels_nothing() {
    let CancelDoor {
        _home,
        door,
        registry,
        relayed,
    } = cancel_door().await;
    let bearer = session_bearer(SESSION_A);
    let answer = post_cancel_body(
        &door,
        &relayed,
        &bound_session_a(&bearer),
        broken_cancel_body("broken-call"),
        None,
    )
    .await;
    let held = (registry.held(&session_a()), registry.buckets());
    let fixture = Fixture::over(Arc::clone(&registry));
    let later = fixture
        .call(&session_a(), "broken-call", "native_tool")
        .await;
    assert_eq!(
        (answer, held, later, fixture.downstream()),
        (
            (
                400,
                Some("application/json".to_owned()),
                r#"{"detail":"There was an error parsing the body"}"#.to_owned(),
                0,
            ),
            (0, 0),
            Some(success("native_tool")),
            1,
        )
    );
}

/// For a bound caller on the native mount, a cancel body one byte above the MCP SDK's
/// 4 MiB cap answers the SDK's 413 (mcp/server/transport_security.py:146-148, :162-164):
/// the plain bytes `Request body too large` with no content type, whether the length is
/// declared or the body arrives chunked. Nothing is cancelled: no tombstone is left, a later
/// call with that id runs, and no request reaches the backend.
#[tokio::test]
#[cfg(unix)]
async fn a_cancel_body_above_the_cap_answers_the_sdks_413_and_cancels_nothing() {
    let CancelDoor {
        _home,
        door,
        registry,
        relayed,
    } = cancel_door().await;
    let bearer = session_bearer(SESSION_A);
    let pairs = bound_session_a(&bearer);
    let declared = oversize_cancel_body("declared-call");
    let declared_length = declared.len();
    let chunked = oversize_cancel_body("chunked-call");
    let chunks: Vec<Result<Frame<bytes::Bytes>, std::io::Error>> = chunked
        .chunks(64 * 1024)
        .map(|chunk| Ok(Frame::data(bytes::Bytes::copy_from_slice(chunk))))
        .collect();
    let answers = [
        post_cancel_body(
            &door,
            &relayed,
            &pairs,
            Body::from(declared),
            Some(declared_length),
        )
        .await,
        post_cancel_body(
            &door,
            &relayed,
            &pairs,
            Body::new(StreamBody::new(futures_util::stream::iter(chunks))),
            None,
        )
        .await,
    ];
    let held = (registry.held(&session_a()), registry.buckets());
    let fixture = Fixture::over(Arc::clone(&registry));
    let mut later = Vec::new();
    for call_id in ["declared-call", "chunked-call"] {
        later.push(fixture.call(&session_a(), call_id, "native_tool").await);
    }
    let too_large = (413, None, "Request body too large".to_owned(), 0);
    assert_eq!(
        (declared_length, answers, held, later, fixture.downstream()),
        (
            BODY_CAP + 1,
            [too_large.clone(), too_large],
            (0, 0),
            vec![Some(success("native_tool")), Some(success("native_tool"))],
            2,
        )
    );
}
