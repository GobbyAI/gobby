//! The preflight client as the gateway's policy seam, over the worker exchange.
//!
//! Every case drives a real exchange driver whose link is a scripted worker: it records each
//! frame written to it and answers from a per-case script, which can hold a reply, lose it,
//! refuse it, or publish another worker generation as it answers. The calls go through the
//! call entry over a Native fixture tool, on a paused clock, so every deadline is exact.
//!
//! - Each op reply maps to one outcome: an allow dispatches the decided call, a deny or an
//!   invalid call answers the op's payload verbatim, a refusal or a reply that fails the
//!   strict decode answers "policy evaluation refused", and every exchange failure answers
//!   "policy evaluation unavailable". Nothing but an allow dispatches.
//! - The dispatcher sets one absolute deadline before the pass and answers at exactly that
//!   instant. The preflight hands the same instant to the exchange, so a request still
//!   queued when it passes is never written. A call that meets a full queue waits for space
//!   until that deadline, and a replaced generation or a closed exchange ends the wait.
//! - An allow stamps the generation that carried it, and an effect runs only while that
//!   generation is still the current one; that holds for the dispatch and for the schema
//!   lease an invalid-call answer latches.
//! - The op request carries the call's typed authority exactly, and an allow builds the
//!   call's authorized scope from that authority and the op's decided pair.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::Request;
use axum::http::request::Parts;
use gobby_core::admission::{AgentClaims, Caller};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::route_family::BoxFut;
use gobby_daemon::lifecycle::worker_exchange::{
    ExchangeClient, ExchangeDriver, ExchangeState, Request as ExchangeRequest, Retire,
};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::authority::{DaemonOwnedAuthority, EffectAuthority};
use gobby_daemon::mcp::call_tool::failure;
use gobby_daemon::mcp::cancel::{CallEntry, EntryCall, Registry, Upstream};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PolicyStamp, PostDispatch, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{
    AfterReply, AfterRequest, Allowed, BeforeReply, BeforeRequest, PREFLIGHT_TIMEOUT, Preflight,
    PreflightError, Served, WorkerHandle, after, outcome, pass_runs,
};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use serde_json::{Map, Value as Json, json};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;

use crate::common::fixture_args::fixture_args;

/// The synthetic server the fixture tools are registered on.
const SERVER: &str = "fixture-preflight";
/// The caller session and project every call is seeded with.
const SESSION: &str = "4d000000-0000-4000-8000-0000000000aa";
const PROJECT: &str = "4d000000-0000-4000-8000-0000000000bb";
/// The project the op answers as the dispatch project.
const DISPATCH_PROJECT: &str = "4d000000-0000-4000-8000-0000000000cc";
/// The generation of the worker every case starts on, and of its replacement.
const GENERATION: u64 = 7;
const NEXT_GENERATION: u64 = 8;

// ---------------------------------------------------------------------------------------
// The scripted worker.

/// How one scripted frame is answered.
enum Answer {
    /// The op's result.
    Result(Json),
    /// An error frame with this code and message.
    Error(&'static str, String),
    /// No reply: the link fails.
    Lost,
}

/// One scripted frame: an optional hold before answering, an optional generation to
/// publish as it answers, and the answer.
struct Step {
    hold: Option<Arc<Notify>>,
    publish: Option<Option<ExchangeClient<Scripted>>>,
    answer: Answer,
}

fn answers(answer: Answer) -> Step {
    Step {
        hold: None,
        publish: None,
        answer,
    }
}

fn reply(result: Json) -> Step {
    answers(Answer::Result(result))
}

fn held(hold: &Arc<Notify>, result: Json) -> Step {
    Step {
        hold: Some(Arc::clone(hold)),
        ..reply(result)
    }
}

/// The watch a generation's exchange is published on.
type Publisher = Arc<watch::Sender<Option<ExchangeClient<Scripted>>>>;

/// What the scripted worker and the fixture share: the script, every frame body written,
/// and one ordered log of frames and dispatches.
#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    frames: Mutex<Vec<Json>>,
    publisher: Mutex<Option<Publisher>>,
    log: Mutex<Vec<String>>,
}

impl Script {
    fn note(&self, entry: String) {
        self.log.lock().expect("the event log").push(entry);
    }

    fn frames(&self) -> Vec<Json> {
        self.frames.lock().expect("the frame log").clone()
    }

    fn frame_count(&self) -> usize {
        self.frames.lock().expect("the frame log").len()
    }

    /// The op request object of frame `index`.
    fn request(&self, index: usize) -> Json {
        self.frames()
            .get(index)
            .map(|body| body["params"]["request"].clone())
            .unwrap_or(Json::Null)
    }
}

/// A worker link that answers from its script.
struct Scripted {
    script: Arc<Script>,
}

impl WorkerChannel for Scripted {
    fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> impl Future<Output = Result<Vec<u8>, ChannelError>> + Send {
        let frame: Json = serde_json::from_slice(request).unwrap_or(Json::Null);
        let script = Arc::clone(&self.script);
        async move {
            script
                .frames
                .lock()
                .expect("the frame log")
                .push(frame["body"].clone());
            script.note("frame".into());
            let step = script
                .steps
                .lock()
                .expect("the script")
                .pop_front()
                .unwrap_or_else(|| answers(Answer::Lost));
            if let Some(hold) = step.hold {
                hold.notified().await;
            }
            if let Some(next) = step.publish {
                let publisher = script.publisher.lock().expect("the publisher").clone();
                if let Some(publisher) = publisher {
                    publisher.send_replace(next);
                }
            }
            let mut envelope = json!({
                "protocol_version": 1,
                "generation": frame["generation"],
                "operation_id": frame["operation_id"],
            });
            match step.answer {
                Answer::Result(result) => envelope["result"] = result,
                Answer::Error(code, message) => {
                    envelope["error"] = json!({"code": code, "message": message});
                }
                Answer::Lost => return Err(ChannelError),
            }
            Ok(envelope.to_string().into_bytes())
        }
    }
}

/// One worker generation: its driver, a client, and the watch the gateway reads.
struct Worker {
    script: Arc<Script>,
    driver: ExchangeDriver,
    client: ExchangeClient<Scripted>,
    current: Publisher,
    _retire: mpsc::UnboundedReceiver<Retire>,
}

impl Worker {
    fn new(generation: u64) -> Self {
        let script = Arc::new(Script::default());
        let (retire, retired) = mpsc::unbounded_channel();
        let session = WorkerSession::new(generation).expect("a nonzero generation");
        let (driver, client) = ExchangeDriver::spawn(
            Scripted {
                script: Arc::clone(&script),
            },
            session,
            retire,
        );
        let current = Arc::new(watch::channel(Some(client.clone())).0);
        *script.publisher.lock().expect("the publisher") = Some(Arc::clone(&current));
        Self {
            script,
            driver,
            client,
            current,
            _retire: retired,
        }
    }

    fn script(&self, steps: impl IntoIterator<Item = Step>) {
        self.script.steps.lock().expect("the script").extend(steps);
    }

    fn handle(&self) -> WorkerHandle<Scripted> {
        WorkerHandle::new(self.current.subscribe())
    }

    /// Queues a request of op `op` directly on the exchange, ahead of any policy pass.
    fn occupy(&self, op: &str) {
        let queued = self.client.try_request(ExchangeRequest::Invoke {
            op: op.into(),
            params: json!({}),
            not_after: None,
        });
        assert!(queued.is_ok(), "the exchange takes the {op} request");
    }

    /// Whether `count` frames were written, after letting every ready task run.
    async fn framed(&self, count: usize) -> bool {
        for _ in 0..1_000 {
            if self.script.frame_count() >= count {
                return true;
            }
            tokio::task::yield_now().await;
        }
        false
    }
}

// ---------------------------------------------------------------------------------------
// The gateway fixture.

/// What the fixture's tools, hooks and stores share.
#[derive(Default)]
struct Shared {
    dispatched: Mutex<Vec<(String, Json)>>,
    leases: AtomicUsize,
    sent: AtomicUsize,
    seen: Mutex<Vec<CallContext>>,
}

/// `native_tool` and `rewrite_target`, each recording its call and answering its name.
struct FixtureFamily {
    shared: Arc<Shared>,
    script: Arc<Script>,
}

fixture_args!(FixtureArgs { "a", "b", "decided" });

impl ToolFamily for FixtureFamily {
    fn server(&self) -> ToolServer {
        let tool = |name: &'static str| {
            let shared = Arc::clone(&self.shared);
            let script = Arc::clone(&self.script);
            ToolDefinition::new(
                name,
                "Fixture tool",
                move |_ctx: ToolContext, FixtureArgs(arguments)| {
                    shared
                        .dispatched
                        .lock()
                        .expect("the dispatch log")
                        .push((name.to_owned(), arguments));
                    script.note(format!("dispatch {name}"));
                    async move { Ok(json!({"success": true, "tool": name})) }
                },
            )
        };
        ToolServer::new(
            SERVER,
            "Fixture preflight server",
            vec![tool("native_tool"), tool("rewrite_target")],
        )
    }
}

/// Seeds every call with the fixture caller and, when given, its authority.
struct FixtureSessions {
    authority: Option<EffectAuthority>,
}

impl CallerSessions for FixtureSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let context = CallContext::new(SESSION, Some(PROJECT.into()));
            Some(match &self.authority {
                Some(authority) => context.with_authority(authority.clone()),
                None => context,
            })
        })
    }
}

/// Keeps the context of every dispatched call, as the post-dispatch hook sees it.
struct SeeingHook {
    shared: Arc<Shared>,
}

impl PostDispatch for SeeingHook {
    fn after<'a>(
        &'a self,
        ctx: &'a CallContext,
        _call: &'a CanonicalCall,
        _result: &'a Json,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.shared.seen.lock().expect("seen").push(ctx.clone()) })
    }
}

/// Counts every schema-lease write.
struct CountingStore {
    shared: Arc<Shared>,
}

impl LeaseStore for CountingStore {
    fn append<'a>(
        &'a self,
        _session_id: &'a str,
        _entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.shared.leases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

/// Counts every upstream send; no case here should make one.
struct CountingUpstream {
    shared: Arc<Shared>,
}

impl Upstream for CountingUpstream {
    fn send<'a>(
        &'a self,
        _inbound: &'a Parts,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Json> {
        Box::pin(async move {
            self.shared.sent.fetch_add(1, Ordering::SeqCst);
            json!({"success": true})
        })
    }
}

/// The authority every fixture caller carries unless a case removes it.
fn authority() -> EffectAuthority {
    EffectAuthority::daemon_owned(
        DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(
            None,
            None,
            Some("pipeline-preflight".into()),
        ))
        .expect("a daemon-owned caller has a daemon-owned authority"),
    )
}

/// A call entry over the fixture tools, with the preflight reading `worker` as its policy.
struct Gateway {
    entry: CallEntry,
    shared: Arc<Shared>,
}

impl Gateway {
    fn new(worker: &Worker) -> Arc<Self> {
        Self::with(worker, Some(authority()))
    }

    fn with(worker: &Worker, authority: Option<EffectAuthority>) -> Arc<Self> {
        let shared = Arc::new(Shared::default());
        let registry = ToolRegistry::new(vec![Box::new(FixtureFamily {
            shared: Arc::clone(&shared),
            script: Arc::clone(&worker.script),
        })])
        .expect("the fixture family composes");
        let policy = Arc::new(Preflight::new(worker.handle())) as Arc<dyn PreDispatch>;
        let entries = ["native_tool", "rewrite_target"]
            .map(|tool| (ToolKey::new(SERVER, tool), Backend::Native));
        let table = BackendTable::new(entries, Some(policy))
            .expect("Native entries build with the preflight bound");
        let tools = NativeTools::new(registry, table, Arc::new(FixtureSessions { authority }))
            .with_post_dispatch(Arc::new(SeeingHook {
                shared: Arc::clone(&shared),
            }))
            .with_leases(Arc::new(Leases::new(Arc::new(CountingStore {
                shared: Arc::clone(&shared),
            }))));
        let entry = CallEntry::new(
            Arc::new(tools),
            Arc::new(Registry::new()),
            Arc::new(CountingUpstream {
                shared: Arc::clone(&shared),
            }),
        );
        Arc::new(Self { entry, shared })
    }

    async fn call(&self, tool: &str, arguments: Json) -> Option<Json> {
        let inbound = Request::new(()).into_parts().0;
        self.entry
            .call(EntryCall {
                inbound: &inbound,
                scope: None,
                call_id: None,
                session_ref: "#1",
                project: None,
                call: CanonicalCall {
                    server: SERVER.into(),
                    tool: tool.into(),
                    arguments: object(arguments),
                },
            })
            .await
    }

    /// The call, run as its own task.
    fn spawn(self: &Arc<Self>, tool: &'static str) -> tokio::task::JoinHandle<Option<Json>> {
        let gateway = Arc::clone(self);
        tokio::spawn(async move { gateway.call(tool, json!({"a": 1})).await })
    }

    fn dispatched(&self) -> Vec<(String, Json)> {
        self.shared
            .dispatched
            .lock()
            .expect("the dispatch log")
            .clone()
    }

    fn leases(&self) -> usize {
        self.shared.leases.load(Ordering::SeqCst)
    }

    fn sent(&self) -> usize {
        self.shared.sent.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<CallContext> {
        self.shared.seen.lock().expect("seen").clone()
    }
}

fn object(value: Json) -> Map<String, Json> {
    match value {
        Json::Object(map) => map,
        _ => Map::new(),
    }
}

// ---------------------------------------------------------------------------------------
// Op replies.

/// An allowing reply deciding `tool` with `arguments`, with `extra` keys merged in.
fn allow(tool: &str, arguments: Json, extra: Json) -> Json {
    let mut reply = json!({
        "decision": "allow",
        "server_name": SERVER,
        "tool_name": tool,
        "arguments": arguments,
        "effective_session_id": SESSION,
        "project_id": PROJECT,
        "dispatch_project_id": DISPATCH_PROJECT,
        "outcome_class": "allowed",
    });
    for (key, value) in object(extra) {
        reply[key] = value;
    }
    reply
}

/// The unchanged allow of the fixture call.
fn allow_as_called() -> Json {
    allow("native_tool", json!({"a": 1}), json!({}))
}

fn without(mut reply: Json, key: &str) -> Json {
    if let Some(map) = reply.as_object_mut() {
        map.remove(key);
    }
    reply
}

fn policy_payload() -> Json {
    json!({"success": false, "error": "blocked by a synthetic rule", "server_name": SERVER})
}

fn invalid_payload() -> Json {
    json!({
        "success": false,
        "error": "arguments do not match the schema",
        "error_code": "INVALID_ARGUMENTS",
        "server_name": SERVER,
        "tool_name": "native_tool",
        "schema": {"type": "object"},
    })
}

fn deny(payload: Json) -> Json {
    json!({"decision": "deny", "payload": payload, "outcome_class": "policy_denied"})
}

fn invalid(payload: Json) -> Json {
    json!({"decision": "invalid", "payload": payload, "outcome_class": "invalid_call"})
}

fn unavailable() -> Json {
    failure("policy evaluation unavailable")
}

fn refused() -> Json {
    failure("policy evaluation refused")
}

/// The answer to a dispatched call of the fixture tool, whose handler returns
/// `{"success": true, "tool": name}`. Python strips a top-level `"success": true` from every
/// internal result before after-workflow and offload (tool_execution.py:760 through
/// internal.py:80-91), and the native dispatch does the same.
fn native_answer(tool: &str) -> Json {
    json!({"tool": tool})
}

// ---------------------------------------------------------------------------------------
// The mapping.

/// The seam's deadline is the preflight timeout, and a Native entry builds with the
/// preflight bound.
#[tokio::test(start_paused = true)]
async fn the_deadline_is_the_preflight_timeout_and_a_native_entry_builds() {
    let worker = Worker::new(GENERATION);
    let preflight = Preflight::new(worker.handle());
    assert_eq!(preflight.deadline(), PREFLIGHT_TIMEOUT);
    assert_eq!(PREFLIGHT_TIMEOUT, Duration::from_secs(30));
    let table = BackendTable::new(
        [(ToolKey::new(SERVER, "native_tool"), Backend::Native)],
        Some(Arc::new(preflight) as Arc<dyn PreDispatch>),
    );
    assert!(table.is_ok());
}

/// Every op reply and every exchange failure gives its answer, and only an allow
/// dispatches. A deny and an invalid call answer the op's payload verbatim.
#[tokio::test(start_paused = true)]
async fn each_op_reply_maps_to_its_answer_and_only_an_allow_dispatches() {
    let rows: Vec<(&str, Step, Json, usize)> = vec![
        (
            "allow",
            reply(allow_as_called()),
            native_answer("native_tool"),
            1,
        ),
        (
            "rewrite",
            reply(allow(
                "rewrite_target",
                json!({"a": 1, "b": 2}),
                json!({"ticket": "ticket-rewrite"}),
            )),
            native_answer("rewrite_target"),
            1,
        ),
        ("deny", reply(deny(policy_payload())), policy_payload(), 0),
        (
            "invalid",
            reply(invalid(invalid_payload())),
            invalid_payload(),
            0,
        ),
        (
            "refused",
            reply(json!({"decision": "refused", "reason": "caller_authority_conflict"})),
            refused(),
            0,
        ),
        (
            "unknown decision",
            reply(json!({"decision": "maybe", "server_name": SERVER})),
            refused(),
            0,
        ),
        (
            "missing field",
            reply(without(allow_as_called(), "server_name")),
            refused(),
            0,
        ),
        (
            "wrong type",
            reply(allow("native_tool", json!("{\"a\": 1}"), json!({}))),
            refused(),
            0,
        ),
        (
            "no dispatch project",
            reply(without(allow_as_called(), "dispatch_project_id")),
            refused(),
            0,
        ),
        (
            "rewrite with neither ticket nor unresolved",
            reply(allow("rewrite_target", json!({"a": 1}), json!({}))),
            refused(),
            0,
        ),
        (
            "op_failed",
            answers(Answer::Error("op_failed", "synthetic failure".into())),
            unavailable(),
            0,
        ),
        (
            "refused before any effect",
            answers(Answer::Error("not_ready", "worker is not ready".into())),
            unavailable(),
            0,
        ),
        ("lost reply", answers(Answer::Lost), unavailable(), 0),
    ];
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (label, step, answer, dispatches) in rows {
        let worker = Worker::new(GENERATION);
        worker.script([step]);
        let gateway = Gateway::new(&worker);
        let got = gateway.call("native_tool", json!({"a": 1})).await;
        observed.push((
            label,
            got,
            gateway.dispatched().len(),
            gateway.sent(),
            gateway.leases(),
            worker.script.frame_count(),
        ));
        // Only the invalid call's argument refusal, which carries a schema, latches the
        // tool's schema lease; no other answer writes one.
        let leases = usize::from(label == "invalid");
        wanted.push((label, Some(answer), dispatches, 0, leases, 1));
    }
    assert_eq!(observed, wanted);
}

/// With no worker published, or an exchange that has closed its admission, the call
/// answers unavailable and writes no frame.
#[tokio::test(start_paused = true)]
async fn no_worker_and_a_closed_exchange_answer_unavailable_with_no_frame() {
    let gone = Worker::new(GENERATION);
    gone.current.send_replace(None);
    let closed = Worker::new(GENERATION);
    closed.driver.stop_admission();
    let mut observed = Vec::new();
    for (label, worker) in [("no worker", &gone), ("closed", &closed)] {
        worker.script([reply(allow_as_called())]);
        let gateway = Gateway::new(worker);
        let got = gateway.call("native_tool", json!({"a": 1})).await;
        observed.push((
            label,
            got,
            gateway.dispatched().len(),
            worker.script.frame_count(),
        ));
    }
    assert_eq!(
        observed,
        vec![
            ("no worker", Some(unavailable()), 0, 0),
            ("closed", Some(unavailable()), 0, 0),
        ]
    );
}

/// The pass runs once, before the dispatch.
#[tokio::test(start_paused = true)]
async fn the_pass_runs_once_and_before_the_dispatch() {
    let worker = Worker::new(GENERATION);
    worker.script([reply(allow_as_called())]);
    let gateway = Gateway::new(&worker);
    let got = gateway.call("native_tool", json!({"a": 1})).await;
    assert_eq!(got, Some(native_answer("native_tool")));
    assert_eq!(
        worker.script.log.lock().expect("the event log").clone(),
        vec!["frame".to_owned(), "dispatch native_tool".to_owned()]
    );
}

/// The op request carries the call as made, the decided pair, and the call's authority
/// exactly as its wire form; an allow stamps the generation and ticket that carried it,
/// builds the authorized scope from that authority and the op's pair, and leaves the
/// dispatcher's one deadline on the context.
#[tokio::test(start_paused = true)]
async fn an_allow_stamps_its_generation_and_builds_the_authorized_scope() {
    let worker = Worker::new(GENERATION);
    worker.script([reply(allow(
        "native_tool",
        json!({"a": 1}),
        json!({"ticket": "ticket-1"}),
    ))]);
    let gateway = Gateway::new(&worker);
    let started = Instant::now();
    let got = gateway.call("native_tool", json!({"a": 1})).await;
    assert_eq!(got, Some(native_answer("native_tool")));

    let frame = worker
        .script
        .frames()
        .first()
        .cloned()
        .unwrap_or(Json::Null);
    assert_eq!(frame["op"], json!("mcp_tool_policy"));
    let request = worker.script.request(0);
    assert_eq!(
        serde_json::to_string(&request["authority"]).ok(),
        Some(authority().to_wire().to_string())
    );
    let call = json!({"server_name": SERVER, "tool_name": "native_tool", "arguments": {"a": 1}});
    let mut expected = call.clone();
    expected["phase"] = json!("before");
    expected["caller"] = call;
    expected["session_id"] = json!(SESSION);
    expected["project_id"] = json!(PROJECT);
    expected["authority"] = authority().to_wire();
    expected["cli_internal"] = json!(false);
    expected["resolve"] = json!(false);
    assert_eq!(request, expected);

    let seen = gateway.seen();
    let context = seen.first().expect("the dispatched call's context");
    assert_eq!(
        context.policy_stamp.get(),
        Some(&PolicyStamp {
            generation: GENERATION,
            ticket: Some("ticket-1".into()),
            unresolved: None,
        })
    );
    assert_eq!(
        context.policy_not_after.get(),
        Some(&(started + PREFLIGHT_TIMEOUT))
    );
    let scope = context.authorized_scope.get();
    assert_eq!(
        scope.map(|scope| (
            scope.authority().clone(),
            scope.session_id().map(str::to_owned),
            scope.project_id().map(str::to_owned),
            scope.dispatch_project_id().map(str::to_owned),
        )),
        Some((
            authority(),
            Some(SESSION.to_owned()),
            Some(PROJECT.to_owned()),
            Some(DISPATCH_PROJECT.to_owned()),
        ))
    );
}

/// A rewrite dispatches the decided tool with the full decided arguments and stamps its
/// ticket; an allow carrying `unresolved` stamps that payload and no ticket.
#[tokio::test(start_paused = true)]
async fn a_rewrite_and_an_unresolved_allow_carry_their_stamps() {
    let unresolved = json!({"success": false, "error": "Unknown server 'elsewhere'"});
    let worker = Worker::new(GENERATION);
    worker.script([
        reply(allow(
            "rewrite_target",
            json!({"a": 1, "decided": true}),
            json!({"ticket": "ticket-rewrite"}),
        )),
        reply(allow(
            "native_tool",
            json!({"a": 1}),
            json!({"unresolved": unresolved}),
        )),
    ]);
    let gateway = Gateway::new(&worker);
    let first = gateway.call("native_tool", json!({"a": 1})).await;
    let second = gateway.call("native_tool", json!({"a": 1})).await;
    assert_eq!(
        (first, second),
        (
            Some(native_answer("rewrite_target")),
            Some(native_answer("native_tool"))
        )
    );
    assert_eq!(
        gateway.dispatched(),
        vec![
            (
                "rewrite_target".to_owned(),
                json!({"a": 1, "decided": true})
            ),
            ("native_tool".to_owned(), json!({"a": 1})),
        ]
    );
    let stamps: Vec<Option<PolicyStamp>> = gateway
        .seen()
        .iter()
        .map(|context| context.policy_stamp.get().cloned())
        .collect();
    assert_eq!(
        stamps,
        vec![
            Some(PolicyStamp {
                generation: GENERATION,
                ticket: Some("ticket-rewrite".into()),
                unresolved: None,
            }),
            Some(PolicyStamp {
                generation: GENERATION,
                ticket: None,
                unresolved: Some(unresolved),
            }),
        ]
    );
}

/// When the op resolves the target, an allow must carry a ticket or an unresolved payload;
/// with neither it is refused.
#[test]
fn a_resolving_allow_needs_a_ticket_or_an_unresolved_payload() {
    let request = BeforeRequest {
        call: CanonicalCall {
            server: SERVER.into(),
            tool: "native_tool".into(),
            arguments: object(json!({"a": 1})),
        },
        session_id: Some(SESSION.into()),
        project_id: Some(PROJECT.into()),
        authority: Some(authority().to_wire()),
        cli_internal: false,
        resolve: true,
    };
    let allowed = |ticket: Option<&str>, unresolved: Option<Json>| {
        BeforeReply::Allow(Box::new(Allowed {
            server_name: SERVER.into(),
            tool_name: "native_tool".into(),
            arguments: object(json!({"a": 1})),
            effective_session_id: Some(SESSION.into()),
            project_id: Some(PROJECT.into()),
            dispatch_project_id: Some(DISPATCH_PROJECT.into()),
            ticket: ticket.map(str::to_owned),
            unresolved,
        }))
    };
    assert_eq!(
        [
            outcome(&request, &allowed(None, None)),
            outcome(&request, &allowed(Some("ticket-1"), None)),
            outcome(&request, &allowed(None, Some(json!({"success": false})))),
            outcome(&request, &BeforeReply::Deny(policy_payload())),
            outcome(&request, &BeforeReply::Invalid(invalid_payload())),
            outcome(
                &request,
                &BeforeReply::Refused("caller_authority_missing".into())
            ),
        ],
        [
            Err(PolicyError::Refused),
            Ok(PolicyOutcome::Allow),
            Ok(PolicyOutcome::Allow),
            Ok(PolicyOutcome::Deny(policy_payload())),
            Ok(PolicyOutcome::Deny(invalid_payload())),
            Err(PolicyError::Refused),
        ]
    );
}

/// A context with no authority sends none, and the call is refused whatever the op says,
/// with nothing dispatched.
#[tokio::test(start_paused = true)]
async fn a_context_without_authority_sends_none_and_is_refused() {
    let worker = Worker::new(GENERATION);
    worker.script([
        reply(json!({"decision": "refused", "reason": "caller_authority_missing"})),
        reply(allow_as_called()),
    ]);
    let gateway = Gateway::with(&worker, None);
    let first = gateway.call("native_tool", json!({"a": 1})).await;
    let second = gateway.call("native_tool", json!({"a": 1})).await;
    let request = worker.script.request(0);
    assert_eq!(
        (
            request.get("phase").cloned(),
            request.get("authority").cloned()
        ),
        (Some(json!("before")), None)
    );
    assert_eq!(
        (first, second, gateway.dispatched().len(), gateway.leases()),
        (Some(refused()), Some(refused()), 0, 0)
    );
}

// ---------------------------------------------------------------------------------------
// The one deadline.

/// A context the dispatcher gave no deadline answers unavailable and writes no frame.
#[tokio::test(start_paused = true)]
async fn a_context_without_a_deadline_writes_no_frame() {
    let worker = Worker::new(GENERATION);
    worker.script([reply(allow_as_called())]);
    let preflight = Preflight::new(worker.handle());
    let context = CallContext::new(SESSION, Some(PROJECT.into())).with_authority(authority());
    let call = CanonicalCall {
        server: SERVER.into(),
        tool: "native_tool".into(),
        arguments: object(json!({"a": 1})),
    };
    let got = preflight.before(&context, &call).await;
    let framed = worker.framed(1).await;
    assert_eq!((got, framed), (Err(PolicyError::Unavailable), false));
}

/// The preflight hands the exchange the context's deadline exactly: a request still queued
/// at that instant is never written, and one dequeued a millisecond earlier is.
#[tokio::test(start_paused = true)]
async fn the_exchange_is_handed_the_context_deadline_exactly() {
    let mut observed = Vec::new();
    for (label, early) in [
        ("at the deadline", Duration::ZERO),
        ("just before", Duration::from_millis(1)),
    ] {
        let worker = Worker::new(GENERATION);
        let stall = Arc::new(Notify::new());
        worker.script([held(&stall, json!({})), reply(allow_as_called())]);
        worker.occupy("synthetic.stall");
        assert!(worker.framed(1).await, "the stalled op is in flight");
        let not_after = Instant::now() + Duration::from_secs(10);
        let preflight = Arc::new(Preflight::new(worker.handle()));
        let context = CallContext::new(SESSION, Some(PROJECT.into())).with_authority(authority());
        context
            .policy_not_after
            .set(not_after)
            .expect("a fresh context has no deadline");
        let pass = tokio::spawn(async move {
            let call = CanonicalCall {
                server: SERVER.into(),
                tool: "native_tool".into(),
                arguments: object(json!({"a": 1})),
            };
            preflight.before(&context, &call).await
        });
        tokio::time::sleep_until(not_after - early).await;
        stall.notify_one();
        let got = pass.await.expect("the pass task");
        observed.push((label, got, worker.script.frame_count()));
    }
    assert_eq!(
        observed,
        vec![
            ("at the deadline", Err(PolicyError::Unavailable), 1),
            ("just before", Ok(PolicyOutcome::Allow), 2),
        ]
    );
}

/// A call queued behind a stalled op answers unavailable at exactly the deadline the
/// dispatcher set; when the stalled op later finishes, the expired request is dequeued and
/// no frame is written for it.
#[tokio::test(start_paused = true)]
async fn a_queued_call_expires_at_the_dispatcher_deadline_with_no_frame() {
    let worker = Worker::new(GENERATION);
    let stall = Arc::new(Notify::new());
    worker.script([held(&stall, json!({})), reply(json!({}))]);
    worker.occupy("synthetic.stall");
    assert!(worker.framed(1).await, "the stalled op is in flight");
    let gateway = Gateway::new(&worker);
    let started = Instant::now();
    let got = gateway.spawn("native_tool").await.expect("the call task");
    let answered = Instant::now();
    stall.notify_one();
    worker.occupy("synthetic.probe");
    assert!(worker.framed(2).await, "the probe is written");
    let ops: Vec<Json> = worker
        .script
        .frames()
        .iter()
        .map(|body| body["op"].clone())
        .collect();
    assert_eq!(
        (got, answered - started, ops, gateway.dispatched().len()),
        (
            Some(unavailable()),
            PREFLIGHT_TIMEOUT,
            vec![json!("synthetic.stall"), json!("synthetic.probe")],
            0
        )
    );
}

/// A worker with one op stalled in flight and the queue behind it full; `then` answers
/// whatever is written after the stalled op.
fn full_queue(then: impl IntoIterator<Item = Step>) -> (Worker, Arc<Notify>) {
    let worker = Worker::new(GENERATION);
    let stall = Arc::new(Notify::new());
    worker.script([held(&stall, json!({}))]);
    worker.script((0..4).map(|_| reply(json!({}))));
    worker.script(then);
    worker.occupy("synthetic.stall");
    (worker, stall)
}

/// Fills `worker`'s queue behind its stalled op.
async fn fill(worker: &Worker) {
    assert!(worker.framed(1).await, "the stalled op is in flight");
    for _ in 0..4 {
        worker.occupy("synthetic.queued");
    }
}

/// The op names of every frame `worker` wrote.
fn ops(worker: &Worker) -> Vec<Json> {
    worker
        .script
        .frames()
        .iter()
        .map(|body| body["op"].clone())
        .collect()
}

/// A full queue that drains before the deadline: the call waits for space, then the op
/// evaluates it and the call answers as it normally would.
#[tokio::test(start_paused = true)]
async fn a_full_queue_that_drains_before_the_deadline_is_evaluated() {
    let (worker, stall) = full_queue([reply(allow_as_called())]);
    fill(&worker).await;
    let gateway = Gateway::new(&worker);
    let call = gateway.spawn("native_tool");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        worker.script.frame_count(),
        1,
        "nothing is written while full"
    );
    stall.notify_one();
    let got = call.await.expect("the call task");
    assert_eq!(
        (
            got,
            gateway.dispatched().len(),
            ops(&worker).last().cloned()
        ),
        (
            Some(native_answer("native_tool")),
            1,
            Some(json!("mcp_tool_policy"))
        )
    );
}

/// A queue that stays full past the dispatcher's deadline answers unavailable at exactly
/// that deadline, and no frame is ever written for the call.
#[tokio::test(start_paused = true)]
async fn a_queue_full_past_the_deadline_answers_unavailable_with_no_frame() {
    let (worker, stall) = full_queue([]);
    fill(&worker).await;
    let gateway = Gateway::new(&worker);
    let started = Instant::now();
    let got = gateway.call("native_tool", json!({"a": 1})).await;
    let answered = Instant::now() - started;
    stall.notify_one();
    assert!(worker.framed(5).await, "the queue drains");
    tokio::time::sleep(PREFLIGHT_TIMEOUT).await;
    assert_eq!(
        (got, answered, gateway.dispatched().len()),
        (Some(unavailable()), PREFLIGHT_TIMEOUT, 0)
    );
    assert!(
        !ops(&worker).contains(&json!("mcp_tool_policy")),
        "no frame for the call: {:?}",
        ops(&worker)
    );
}

/// A generation replaced, or an exchange closing its admission, while a call waits for
/// queue space answers that call unavailable once it happens, well before the deadline:
/// the waiting request is never written to the replacement or to the old generation.
#[tokio::test(start_paused = true)]
async fn a_fence_crossed_while_waiting_for_queue_space_answers_unavailable_with_no_frame() {
    let fenced_after = Duration::from_secs(5);
    let mut observed = Vec::new();
    for label in ["replaced", "closed"] {
        let (worker, stall) = full_queue([]);
        fill(&worker).await;
        let next = Worker::new(NEXT_GENERATION);
        next.script([reply(allow_as_called())]);
        let gateway = Gateway::new(&worker);
        let started = Instant::now();
        let call = gateway.spawn("native_tool");
        tokio::time::sleep(fenced_after).await;
        let waiting = !call.is_finished();
        match label {
            "replaced" => {
                worker.current.send_replace(Some(next.client.clone()));
            }
            _ => worker.driver.stop_admission(),
        }
        let got = call.await.expect("the call task");
        let answered = Instant::now() - started;
        stall.notify_one();
        tokio::time::sleep(PREFLIGHT_TIMEOUT).await;
        observed.push((
            label,
            got,
            waiting && answered < PREFLIGHT_TIMEOUT,
            ops(&worker).contains(&json!("mcp_tool_policy")),
            next.script.frame_count(),
            gateway.dispatched().len(),
        ));
    }
    assert_eq!(
        observed,
        vec![
            ("replaced", Some(unavailable()), true, false, 0, 0),
            ("closed", Some(unavailable()), true, false, 0, 0),
        ]
    );
}

/// A frame written before the deadline whose reply lands after it answers unavailable with
/// nothing dispatched, sent upstream or leased by the gateway. The worker's own pass writes
/// for that call may still land, as Python's before pass has no timeout: a declared
/// divergence. The late reply is dropped, and the next call gets its own decision.
#[tokio::test(start_paused = true)]
async fn a_late_reply_is_dropped_and_the_next_call_gets_its_own_decision() {
    let worker = Worker::new(GENERATION);
    let late = Arc::new(Notify::new());
    worker.script([
        held(
            &late,
            allow(
                "rewrite_target",
                json!({"late": true}),
                json!({"ticket": "ticket-late"}),
            ),
        ),
        reply(allow_as_called()),
    ]);
    let gateway = Gateway::new(&worker);
    let started = Instant::now();
    let first = gateway.spawn("native_tool");
    assert!(worker.framed(1).await, "the first call's frame is written");
    let first = first.await.expect("the first call task");
    let first_at = Instant::now() - started;
    let second = gateway.spawn("native_tool");
    tokio::task::yield_now().await;
    late.notify_one();
    let second = second.await.expect("the second call task");
    assert_eq!(
        (
            first,
            first_at,
            second,
            gateway.dispatched(),
            gateway.sent(),
            gateway.leases(),
            worker.script.frame_count()
        ),
        (
            Some(unavailable()),
            PREFLIGHT_TIMEOUT,
            Some(native_answer("native_tool")),
            vec![("native_tool".to_owned(), json!({"a": 1}))],
            0,
            0,
            2
        )
    );
}

// ---------------------------------------------------------------------------------------
// The generation fence.

/// A stamp admits an effect only while its generation is the one published.
#[tokio::test(start_paused = true)]
async fn admits_effect_follows_the_published_generation() {
    let worker = Worker::new(GENERATION);
    let next = Worker::new(NEXT_GENERATION);
    let preflight = Preflight::new(worker.handle());
    let stamp = |generation| PolicyStamp {
        generation,
        ticket: None,
        unresolved: None,
    };
    let mut observed = vec![(
        "same",
        preflight.admits_effect(&stamp(GENERATION)),
        preflight.admits_effect(&stamp(NEXT_GENERATION)),
    )];
    worker.current.send_replace(Some(next.client.clone()));
    observed.push((
        "replaced",
        preflight.admits_effect(&stamp(GENERATION)),
        preflight.admits_effect(&stamp(NEXT_GENERATION)),
    ));
    worker.current.send_replace(None);
    observed.push((
        "none",
        preflight.admits_effect(&stamp(GENERATION)),
        preflight.admits_effect(&stamp(NEXT_GENERATION)),
    ));
    assert_eq!(
        observed,
        vec![
            ("same", true, false),
            ("replaced", false, true),
            ("none", false, false)
        ]
    );
}

/// A generation replaced as the allow is delivered authorizes no effect: the call answers
/// unavailable with nothing dispatched or leased. An invalid-call answer is still answered,
/// but its schema lease is written only when no replacement happened; a policy denial and a
/// refusal write none.
#[tokio::test(start_paused = true)]
async fn a_replaced_generation_admits_no_effect_and_no_policy_derived_lease() {
    let mut observed = Vec::new();
    // Each case: the op's answer, whether a new generation (`Some(true)`) or none
    // (`Some(false)`) is published as it is delivered, the gateway's answer, and the
    // dispatches and lease writes it makes.
    type Case = (&'static str, Json, Option<bool>, Json, usize, usize);
    let cases: Vec<Case> = vec![
        (
            "allow, replaced",
            allow_as_called(),
            Some(true),
            unavailable(),
            0,
            0,
        ),
        (
            "allow, withdrawn",
            allow_as_called(),
            Some(false),
            unavailable(),
            0,
            0,
        ),
        (
            "invalid, replaced",
            invalid(invalid_payload()),
            Some(true),
            invalid_payload(),
            0,
            0,
        ),
        (
            "invalid",
            invalid(invalid_payload()),
            None,
            invalid_payload(),
            0,
            1,
        ),
        (
            "policy deny",
            deny(policy_payload()),
            None,
            policy_payload(),
            0,
            0,
        ),
        (
            "refused",
            json!({"decision": "refused", "reason": "caller_authority_conflict"}),
            None,
            refused(),
            0,
            0,
        ),
    ];
    let mut wanted = Vec::new();
    for (label, answer, replace, expected, dispatches, leases) in cases {
        let worker = Worker::new(GENERATION);
        let next = Worker::new(NEXT_GENERATION);
        let publish = replace.map(|replaced| replaced.then(|| next.client.clone()));
        worker.script([Step {
            hold: None,
            publish,
            answer: Answer::Result(answer),
        }]);
        let gateway = Gateway::new(&worker);
        let got = gateway.call("native_tool", json!({"a": 1})).await;
        observed.push((
            label,
            got,
            gateway.dispatched().len(),
            gateway.leases(),
            gateway.sent(),
        ));
        wanted.push((label, Some(expected), dispatches, leases, 0));
    }
    assert_eq!(observed, wanted);
}

/// A decision delivered after its exchange closed admission authorizes no effect, even while
/// its generation is still the one published: an allow answers unavailable with nothing
/// dispatched, and an invalid-call answer is answered with no schema lease written.
#[tokio::test(start_paused = true)]
async fn a_decision_consumed_after_its_exchange_closed_admits_no_effect_while_still_published() {
    let mut observed = Vec::new();
    let cases = [
        ("allow", allow_as_called(), unavailable()),
        ("invalid", invalid(invalid_payload()), invalid_payload()),
    ];
    let mut wanted = Vec::new();
    for (label, answer, expected) in cases {
        let worker = Worker::new(GENERATION);
        let hold = Arc::new(Notify::new());
        worker.script([held(&hold, answer)]);
        let gateway = Gateway::new(&worker);
        let call = gateway.spawn("native_tool");
        assert!(
            worker.framed(1).await,
            "the {label} decision's frame is written"
        );
        worker.driver.stop_admission();
        for _ in 0..1_000 {
            if !matches!(worker.driver.state(), ExchangeState::Open) {
                break;
            }
            tokio::task::yield_now().await;
        }
        let closed = worker.driver.state();
        let published = worker.handle().generation();
        hold.notify_one();
        let got = call.await.expect("the call task");
        observed.push((
            label,
            closed,
            published,
            got,
            gateway.dispatched().len(),
            gateway.leases(),
            gateway.sent(),
        ));
        wanted.push((
            label,
            ExchangeState::Stopping,
            Some(GENERATION),
            Some(expected),
            0,
            0,
            0,
        ));
    }
    assert_eq!(observed, wanted);
}

// ---------------------------------------------------------------------------------------
// The pass and the after phase.

/// `/mcp` always takes the pass, an in-process call never does, and a REST call takes it
/// when it carries the wrapper marker or its credential is bound to a session.
#[test]
fn pass_runs_follows_the_served_kind_the_marker_and_the_bound_session() {
    let api_key = Caller::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: "key-1".into(),
    };
    let browser = Caller::Browser {
        user_id: "user-1".into(),
    };
    let agent = Caller::Agent(AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: "machine-1".into(),
        agent_run_id: Some("run-1".into()),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    });
    let rows = [
        (Served::Mcp, false, &api_key, true),
        (Served::Mcp, false, &agent, true),
        (Served::InProcess, true, &agent, false),
        (Served::RestCall, false, &api_key, false),
        (Served::RestCall, true, &api_key, true),
        (Served::RestCall, false, &browser, false),
        (Served::RestCall, false, &agent, true),
        (Served::RestPerTool, false, &agent, true),
        (Served::RestPerTool, true, &browser, true),
        (Served::RestPerTool, false, &api_key, false),
    ];
    let observed: Vec<_> = rows
        .iter()
        .map(|(served, marker, caller, _)| pass_runs(*served, *marker, caller))
        .collect();
    let wanted: Vec<_> = rows.iter().map(|row| row.3).collect();
    assert_eq!(observed, wanted);
}

/// The after phase sends the authorized scope and the dispatched call; a request over the
/// frame bound is skipped with no frame, and a failed op answers unavailable once, with no
/// second send.
#[tokio::test(start_paused = true)]
async fn the_after_phase_sends_the_scope_and_skips_an_oversized_result() {
    let worker = Worker::new(GENERATION);
    worker.script([
        reply(allow_as_called()),
        reply(json!({"after_ran": true, "tracked": true})),
        answers(Answer::Error("op_failed", "synthetic failure".into())),
    ]);
    let gateway = Gateway::new(&worker);
    let got = gateway.call("native_tool", json!({"a": 1})).await;
    assert_eq!(got, Some(native_answer("native_tool")));
    let scope = gateway
        .seen()
        .first()
        .and_then(|context| context.authorized_scope.get().cloned());
    assert!(
        scope.is_some(),
        "the allowed call's context carries its authorized scope"
    );
    let Some(scope) = scope else { return };
    let call = CanonicalCall {
        server: SERVER.into(),
        tool: "native_tool".into(),
        arguments: object(json!({"a": 1})),
    };
    let request = |result: Json| AfterRequest {
        caller: call.clone(),
        dispatched: call.clone(),
        scope: scope.clone(),
        cli_internal: false,
        result_type: "dict".into(),
        result,
    };
    let handle = worker.handle();
    let ran = after(&handle, &request(native_answer("native_tool"))).await;
    let sent = worker.script.request(1);
    let oversized = after(
        &handle,
        &request(json!({"text": "x".repeat(17 * 1024 * 1024)})),
    )
    .await;
    let frames_after_oversized = worker.script.frame_count();
    let failed = after(&handle, &request(native_answer("native_tool"))).await;
    let identity =
        json!({"server_name": SERVER, "tool_name": "native_tool", "arguments": {"a": 1}});
    assert_eq!(
        sent,
        json!({
            "phase": "after",
            "caller": identity,
            "final": identity,
            "effective_session_id": SESSION,
            "project_id": PROJECT,
            "dispatch_project_id": DISPATCH_PROJECT,
            "authority": authority().to_wire(),
            "cli_internal": false,
            "result_type": "dict",
            "result": native_answer("native_tool"),
        })
    );
    assert_eq!(
        (
            ran,
            oversized,
            frames_after_oversized,
            failed,
            worker.script.frame_count()
        ),
        (
            Ok(AfterReply {
                after_ran: true,
                after_error: None,
                tracked: true,
                refused: None,
                direct_completion: false,
            }),
            Err(PreflightError::TooLarge),
            2,
            Err(PreflightError::Unavailable),
            3
        )
    );
}

/// The resolving form, which the Proxy backend's calls pass, asks the op to resolve the
/// decided target, so an unchanged allow must carry a ticket: one without a ticket or an
/// unresolved payload is refused, and one with a ticket is allowed. The plain form asks
/// for no resolution.
#[tokio::test(start_paused = true)]
async fn the_resolving_form_asks_the_op_to_resolve_and_needs_a_ticket() {
    let worker = Worker::new(GENERATION);
    worker.script([
        reply(allow_as_called()),
        reply(allow(
            "native_tool",
            json!({"a": 1}),
            json!({"ticket": "ticket-r"}),
        )),
        reply(allow_as_called()),
    ]);
    let call = CanonicalCall {
        server: SERVER.into(),
        tool: "native_tool".into(),
        arguments: object(json!({"a": 1})),
    };
    let context = || {
        let context = CallContext::new(SESSION, Some(PROJECT.into())).with_authority(authority());
        let _ = context
            .policy_not_after
            .set(Instant::now() + PREFLIGHT_TIMEOUT);
        context
    };
    let resolving = Preflight::resolving(worker.handle());
    let unticketed = resolving.before(&context(), &call).await;
    let ticketed = resolving.before(&context(), &call).await;
    let plain = Preflight::new(worker.handle())
        .before(&context(), &call)
        .await;
    let asked: Vec<Json> = (0..3)
        .map(|index| worker.script.request(index)["resolve"].clone())
        .collect();
    assert_eq!(
        (unticketed, ticketed, plain, asked),
        (
            Err(PolicyError::Refused),
            Ok(PolicyOutcome::Allow),
            Ok(PolicyOutcome::Allow),
            vec![json!(true), json!(true), json!(false)],
        )
    );
}
