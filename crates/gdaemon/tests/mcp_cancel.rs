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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::Request;
use axum::http::request::Parts;
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::cancel::{
    CallEntry, EntryCall, PER_SCOPE, RETENTION, Refused, Registry, SWEEP_EVERY, Scope, Upstream,
};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

/// The synthetic server every fixture tool is registered on.
const SERVER: &str = "fixture-cancel";

/// The caller session reference every call names, and what it resolves to.
const CALLER_REF: &str = "#11";
const CALLER_SESSION: &str = "4c000000-0000-4000-8000-0000000000aa";
const CALLER_PROJECT: &str = "4c000000-0000-4000-8000-0000000000bb";

/// The fixture's tools, one per backend a call reaches.
const TOOLS: [&str; 3] = ["native_tool", "proxy_tool", "compare_tool"];

/// The bound sessions of two scoped callers.
fn session_a() -> Scope {
    Scope::new("4c000000-0000-4000-8000-00000000000a")
}

fn session_b() -> Scope {
    Scope::new("4c000000-0000-4000-8000-00000000000b")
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
        ToolServer::new(
            SERVER,
            "Fixture cancel server",
            vec![native, unreached("proxy_tool"), unreached("compare_tool")],
        )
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
            (reference == CALLER_REF).then(|| CallContext {
                session_id: CALLER_SESSION.into(),
                project_id: Some(CALLER_PROJECT.into()),
            })
        })
    }
}

/// An upstream that counts each send, passes the upstream park, and answers.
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
            json!({"success": true, "via": "upstream", "tool": call.tool})
        })
    }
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
        let shared = Arc::new(Shared::default());
        let registry = ToolRegistry::new(vec![Box::new(FixtureFamily {
            shared: Arc::clone(&shared),
        })])
        .expect("the fixture family composes");
        let entries: Vec<(ToolKey, Backend)> = TOOLS
            .iter()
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
        );
        let cancel = Arc::new(Registry::new());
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
        let (inbound, ()) = Request::new(()).into_parts();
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
                    arguments: Map::new(),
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

/// The result each fixture backend answers for `tool`.
fn success(tool: &str) -> Value {
    match backend_of(tool) {
        Backend::Native => json!({"success": true, "via": "native"}),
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

#[tokio::test(start_paused = true)]
async fn a_dropped_call_leaves_a_completed_marker_and_no_running_registration() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for tool in TOOLS {
        let fixture = Fixture::new();
        let park = fixture.backend_park(tool);
        park.arm();
        let call = fixture.spawn(session_a(), "call-1", tool);
        let running = park.reached().await;
        call.abort();
        let dropped = call.await.is_err_and(|error| error.is_cancelled());
        let cancel = fixture.registry.cancel(&session_a(), "call-1");
        let completed = fixture.admit(&session_a(), "call-1");
        tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
        let expired = fixture.admit(&session_a(), "call-1");
        observed.push((tool, running, dropped, cancel, completed, expired));
        expected.push((
            tool,
            true,
            true,
            false,
            Err(Refused::DuplicateCallId),
            Ok(()),
        ));
    }
    assert_eq!(observed, expected);
}
