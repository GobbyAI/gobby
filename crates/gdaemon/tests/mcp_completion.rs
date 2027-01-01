//! The completion pipeline as the gateway's post-dispatch hook, over a Native fixture tool.
//!
//! Every case runs the call entry with the preflight client as its policy and completion as
//! its post-dispatch hook, both over a scripted worker exchange, and completion's offload
//! store on a fresh run database of the isolated test hub.
//!
//! - A Native call takes the policy op once and first; after its dispatch the op's after
//!   phase runs with the call's authorized scope, then a large result is offloaded into the
//!   scope's dispatch project, then the call entry's schema-lease latch runs once on what
//!   completion answered.
//! - A result Python classifies failed stays inline.
//! - The handler is given the scope's session and dispatch project.
//! - An in-process call carries a daemon-owned scope with the step's pair, takes no op and
//!   never offloads.
//! - A dispatched pair other than the scope's answers `DISPATCH_SCOPE_MISMATCH`, and then no
//!   after phase runs, nothing is stored and no lease is written.
//! - A call that is never dispatched completes nothing, and an after phase that fails keeps
//!   the result with no second dispatch.
//! - A store whose lease epoch the hub has moved past writes nothing and answers the
//!   store-failure envelope.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::Request;
use axum::http::request::Parts;
use gobby_core::admission::Caller;
use gobby_core::mcp::{
    LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry,
    ToolServer,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, Retire};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::authority::{
    AuthorityClass, DaemonOwnedAuthority, DispatchedPair, EffectAuthority,
};
use gobby_daemon::mcp::cancel::{CallEntry, EntryCall, InProcessCall, Registry, Upstream};
use gobby_daemon::mcp::completion::{Completion, CompletionInput};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PostDispatch, PreDispatch};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::leases::{LeaseError, LeaseStore, Leases};
use gobby_daemon::mcp::preflight::{Preflight, Served, WorkerHandle};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, Value as Json, json};
use tokio::sync::{mpsc, watch};

use crate::fixture_database::migrated_database;

#[path = "mcp_completion/skills_delivery.rs"]
mod skills_delivery;

/// The synthetic server the fixture tools are registered on.
const SERVER: &str = "fixture-completion";
/// The caller session and project every call is seeded with.
const SESSION: &str = "4e000000-0000-4000-8000-0000000000aa";
const PROJECT: &str = "4e000000-0000-4000-8000-0000000000bb";
/// The project the op answers as the dispatch project.
const DISPATCH_PROJECT: &str = "4e000000-0000-4000-8000-0000000000cc";
/// A session and a project no scope names.
const OTHER_SESSION: &str = "4e000000-0000-4000-8000-0000000000dd";
const OTHER_PROJECT: &str = "4e000000-0000-4000-8000-0000000000ee";
/// The deployment whose lease epoch the fenced case rotates.
const DEPLOYMENT: &str = "4e4e4e4e4e4e4e4e";
/// Characters in a large fixture result: over the default offload threshold of 15,000.
const LARGE: usize = 20_000;

// ---------------------------------------------------------------------------------------
// The scripted worker.

/// One scripted answer: the op's result, or a lost reply.
enum Step {
    Result(Json),
    Lost,
}

/// What the scripted worker, the fixture tools, the hook and the lease store share: the
/// script, every op request written, and one ordered log of frames, dispatches, completions
/// and lease writes.
#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<Json>>,
    log: Mutex<Vec<String>>,
    dispatches: AtomicUsize,
    leases: AtomicUsize,
    /// The session and project each handler call was given.
    handed: Mutex<Vec<(Option<String>, Option<String>)>>,
    /// The principal each handler call was given.
    principals: Mutex<Vec<Option<String>>>,
    callers: Mutex<Vec<Option<ToolCaller>>>,
}

impl Script {
    fn note(&self, entry: String) {
        self.log.lock().expect("the event log").push(entry);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().expect("the event log").clone()
    }

    fn requests(&self) -> Vec<Json> {
        self.requests.lock().expect("the request log").clone()
    }

    /// The phase of each op request written, in order.
    fn phases(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|request| request["phase"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    fn handed(&self) -> Vec<(Option<String>, Option<String>)> {
        self.handed.lock().expect("the handed pairs").clone()
    }

    fn principals(&self) -> Vec<Option<String>> {
        self.principals.lock().expect("the principals").clone()
    }

    fn callers(&self) -> Vec<Option<ToolCaller>> {
        self.callers.lock().expect("the callers").clone()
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
                .requests
                .lock()
                .expect("the request log")
                .push(frame["body"]["params"]["request"].clone());
            script.note("frame".into());
            let step = script
                .steps
                .lock()
                .expect("the script")
                .pop_front()
                .unwrap_or(Step::Lost);
            let mut envelope = json!({
                "protocol_version": 1,
                "generation": frame["generation"],
                "operation_id": frame["operation_id"],
            });
            match step {
                Step::Result(result) => envelope["result"] = result,
                Step::Lost => return Err(ChannelError),
            }
            Ok(envelope.to_string().into_bytes())
        }
    }
}

/// One worker generation, published on the watch the preflight and completion read.
struct Worker {
    script: Arc<Script>,
    _driver: ExchangeDriver,
    current: watch::Sender<Option<ExchangeClient<Scripted>>>,
    _retire: mpsc::UnboundedReceiver<Retire>,
}

impl Worker {
    fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        let script = Arc::new(Script::default());
        script.steps.lock().expect("the script").extend(steps);
        let (retire, retired) = mpsc::unbounded_channel();
        let session = WorkerSession::new(7).expect("a nonzero generation");
        let (driver, client) = ExchangeDriver::spawn(
            Scripted {
                script: Arc::clone(&script),
            },
            session,
            retire,
        );
        Self {
            script,
            _driver: driver,
            current: watch::channel(Some(client)).0,
            _retire: retired,
        }
    }

    fn handle(&self) -> WorkerHandle<Scripted> {
        WorkerHandle::new(self.current.subscribe())
    }
}

// ---------------------------------------------------------------------------------------
// The gateway fixture.

/// `large_tool` answers a large success, `failing_tool` a large failure, `refusing_tool`
/// refuses its arguments, and `ranged_tool` takes two required integers. Each notes its
/// dispatch and the pair its handler was given.
struct FixtureFamily {
    script: Arc<Script>,
}

impl FixtureFamily {
    fn note(script: &Script, name: &str, ctx: &ToolContext) {
        script.dispatches.fetch_add(1, Ordering::SeqCst);
        script.note(format!("dispatch {name}"));
        script
            .handed
            .lock()
            .expect("the handed pairs")
            .push((ctx.session_id.clone(), ctx.project_id.clone()));
        script
            .principals
            .lock()
            .expect("the principals")
            .push(ctx.principal.clone());
        script
            .callers
            .lock()
            .expect("the callers")
            .push(ctx.caller.clone());
    }
}

/// The large success `large_tool` answers.
fn large_success() -> Json {
    json!({"success": true, "body": "x".repeat(LARGE)})
}

fn normalized_large_success() -> Json {
    json!({"body": "x".repeat(LARGE)})
}

/// The large failure `failing_tool` answers.
fn large_failure() -> Json {
    json!({"success": false, "error": "y".repeat(LARGE)})
}

impl ToolFamily for FixtureFamily {
    fn server(&self) -> ToolServer {
        let answering = |name: &'static str, answer: fn() -> Json| {
            let script = Arc::clone(&self.script);
            ToolDefinition::new(
                name,
                "Fixture tool",
                move |ctx: ToolContext, _arguments: Json| {
                    Self::note(&script, name, &ctx);
                    async move { Ok(answer()) }
                },
            )
        };
        let refusing = {
            let script = Arc::clone(&self.script);
            ToolDefinition::new(
                "refusing_tool",
                "Fixture tool",
                move |ctx: ToolContext, _arguments: Json| {
                    Self::note(&script, "refusing_tool", &ctx);
                    async {
                        Err(ToolError::InvalidArguments(
                            "fixture refuses its arguments".into(),
                        ))
                    }
                },
            )
        };
        let ranged = {
            let script = Arc::clone(&self.script);
            ToolDefinition::new(
                "ranged_tool",
                "Fixture tool",
                move |ctx: ToolContext, _range: std::ops::Range<i64>| {
                    Self::note(&script, "ranged_tool", &ctx);
                    async { Ok(json!({"success": true})) }
                },
            )
        };
        ToolServer::new(
            SERVER,
            "Fixture completion server",
            vec![
                answering("large_tool", large_success),
                answering("failing_tool", large_failure),
                refusing,
                ranged,
            ],
        )
    }
}

const TOOLS: [&str; 4] = ["large_tool", "failing_tool", "refusing_tool", "ranged_tool"];

/// Seeds every call with the fixture caller and its authority.
struct FixtureSessions;

impl CallerSessions for FixtureSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async {
            Some(CallContext::new(SESSION, Some(PROJECT.into())).with_authority(authority()))
        })
    }
}

/// What completion was handed for one call.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    served: Served,
    class: AuthorityClass,
    session_id: Option<String>,
    project_id: Option<String>,
    dispatch_project_id: Option<String>,
    dispatched_pair: (Option<String>, Option<String>),
    enforce: bool,
    offload: bool,
}

/// Completion behind a recorder: it keeps what each call handed completion, can replace
/// the dispatched pair a call reports, and notes when completion has answered.
struct Recording {
    inner: Completion<Scripted>,
    script: Arc<Script>,
    tamper: Option<(&'static str, &'static str)>,
    seen: Mutex<Vec<Seen>>,
}

impl PostDispatch for Recording {
    fn after<'a>(
        &'a self,
        ctx: &'a CallContext,
        call: &'a CanonicalCall,
        result: &'a Json,
    ) -> BoxFut<'a, ()> {
        self.inner.after(ctx, call, result)
    }

    fn complete<'a>(&'a self, mut input: CompletionInput<'a>) -> BoxFut<'a, Json> {
        Box::pin(async move {
            let owned = |value: Option<&str>| value.map(str::to_owned);
            self.seen.lock().expect("seen").push(Seen {
                served: input.served,
                class: input.scope.authority().class(),
                session_id: owned(input.scope.session_id()),
                project_id: owned(input.scope.project_id()),
                dispatch_project_id: owned(input.scope.dispatch_project_id()),
                dispatched_pair: (
                    owned(input.dispatched_pair.session_id),
                    owned(input.dispatched_pair.project_id),
                ),
                enforce: input.enforce,
                offload: input.offload,
            });
            self.script.note("complete".into());
            if let Some((session_id, project_id)) = self.tamper {
                input.dispatched_pair = DispatchedPair {
                    session_id: Some(session_id),
                    project_id: Some(project_id),
                };
            }
            let result = self.inner.complete(input).await;
            self.script.note("completed".into());
            result
        })
    }
}

/// Notes every schema-lease write.
struct NotingStore {
    script: Arc<Script>,
}

impl LeaseStore for NotingStore {
    fn append<'a>(
        &'a self,
        _session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            self.script.leases.fetch_add(1, Ordering::SeqCst);
            self.script.note(format!("lease {entry}"));
            Ok(())
        })
    }
}

/// No fixture tool is sent upstream.
struct NoUpstream;

impl Upstream for NoUpstream {
    fn send<'a>(
        &'a self,
        _inbound: &'a Parts,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Json> {
        Box::pin(async { json!({"success": false, "error": "no fixture tool is upstream"}) })
    }
}

/// The authority every fixture caller carries.
fn authority() -> EffectAuthority {
    EffectAuthority::daemon_owned(
        DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(
            None,
            None,
            Some("pipeline-completion".into()),
        ))
        .expect("a daemon-owned caller has a daemon-owned authority"),
    )
}

/// The daemon-owned authority of an in-process step launched by a synthetic API key.
fn in_process_authority() -> DaemonOwnedAuthority {
    let launcher = Caller::ApiKey {
        user_id: "4e000000-0000-4000-8000-000000000001".into(),
        machine_id: "4e000000-0000-4000-8000-000000000002".into(),
        key_id: "fixture-key".into(),
    };
    DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(
        Some(&launcher),
        None,
        Some("pipeline-in-process".into()),
    ))
    .expect("a daemon-owned caller has a daemon-owned authority")
}

/// A call entry over the fixture tools, with the preflight and completion over `worker`.
struct Gateway {
    entry: CallEntry,
    hook: Arc<Recording>,
    script: Arc<Script>,
}

impl Gateway {
    fn new(
        worker: &Worker,
        pool: &Arc<Pool>,
        tamper: Option<(&'static str, &'static str)>,
    ) -> Self {
        let script = Arc::clone(&worker.script);
        let registry = ToolRegistry::new(vec![Box::new(FixtureFamily {
            script: Arc::clone(&script),
        })])
        .expect("the fixture family composes");
        let policy = Arc::new(Preflight::new(worker.handle())) as Arc<dyn PreDispatch>;
        let entries = TOOLS.map(|tool| (ToolKey::new(SERVER, tool), Backend::Native));
        let table = BackendTable::new(entries, Some(policy))
            .expect("Native entries build with the preflight bound");
        let hook = Arc::new(Recording {
            inner: Completion::new(worker.handle(), Arc::clone(pool)),
            script: Arc::clone(&script),
            tamper,
            seen: Mutex::new(Vec::new()),
        });
        let tools = NativeTools::new(registry, table, Arc::new(FixtureSessions))
            .with_post_dispatch(Arc::clone(&hook) as Arc<dyn PostDispatch>)
            .with_leases(Arc::new(Leases::new(Arc::new(NotingStore {
                script: Arc::clone(&script),
            }))));
        let entry = CallEntry::new(
            Arc::new(tools),
            Arc::new(Registry::new()),
            Arc::new(NoUpstream),
        );
        Self {
            entry,
            hook,
            script,
        }
    }

    fn call_of(tool: &str) -> CanonicalCall {
        CanonicalCall {
            server: SERVER.into(),
            tool: tool.into(),
            arguments: Map::new(),
        }
    }

    async fn call(&self, tool: &str) -> Option<Json> {
        let inbound = Request::new(()).into_parts().0;
        self.entry
            .call(EntryCall {
                inbound: &inbound,
                scope: None,
                call_id: None,
                session_ref: "#1",
                project: None,
                call: Self::call_of(tool),
            })
            .await
    }

    async fn in_process(&self, tool: &str) -> Json {
        self.in_process_as(tool, in_process_authority()).await
    }

    async fn in_process_as(&self, tool: &str, authority: DaemonOwnedAuthority) -> Json {
        self.entry
            .call_in_process(InProcessCall {
                authority,
                session_id: Some(SESSION),
                project_id: Some(PROJECT),
                call: Self::call_of(tool),
            })
            .await
    }

    fn seen(&self) -> Vec<Seen> {
        self.hook.seen.lock().expect("seen").clone()
    }
}

/// The op's allow of `tool` as called, deciding the fixture pair and dispatch project.
fn allow(tool: &str) -> Step {
    Step::Result(json!({
        "decision": "allow",
        "server_name": SERVER,
        "tool_name": tool,
        "arguments": {},
        "effective_session_id": SESSION,
        "project_id": PROJECT,
        "dispatch_project_id": DISPATCH_PROJECT,
        "outcome_class": "allowed",
    }))
}

/// The op's after phase that ran and tracked the call.
fn after_ran() -> Step {
    Step::Result(json!({"after_ran": true, "tracked": true}))
}

// ---------------------------------------------------------------------------------------
// The run database.

/// A run database with the schema and the fixture projects, and a pool to it. The pool and
/// its runtime are dropped before the database.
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
                "INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-project'), \
                 ('{DISPATCH_PROJECT}', 'fixture-dispatch-project');"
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
                    application_name: "gobby-gdaemon-mcp-completion-test".into(),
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

    /// Sets the epoch the hub holds for the fixture deployment.
    fn hold_epoch(&self, epoch: i64) {
        let mut client =
            connect_readwrite_without_grant(self.run.url()).expect("connect the run database");
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, \
                 grant_signing_secret) VALUES ($1, $2, 'fixture') \
                 ON CONFLICT (deployment_token) DO UPDATE \
                 SET fencing_epoch = EXCLUDED.fencing_epoch",
                &[&DEPLOYMENT, &epoch],
            )
            .expect("set the deployment epoch");
    }

    /// Every stored result: its project, session, server and tool.
    fn stored(&self) -> Vec<(String, Option<String>, String, String)> {
        let mut client =
            connect_readwrite_without_grant(self.run.url()).expect("connect the run database");
        client
            .query(
                "SELECT project_id::text, session_id::text, server_name, tool_name \
                 FROM tool_results ORDER BY created_at",
                &[],
            )
            .expect("read the stored results")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect()
    }
}

/// The result's error code, when it has one.
fn error_code(result: &Json) -> Option<&str> {
    result.get("error_code").and_then(Json::as_str)
}

/// The shape of an offload envelope: offloaded, with a result id.
fn offloaded(result: &Json) -> bool {
    result.get("offloaded") == Some(&json!(true))
        && result.get("result_id").is_some_and(Json::is_string)
}

// ---------------------------------------------------------------------------------------
// Cases.

/// A Native call takes the op once and first, its after phase runs with the authorized
/// scope's pair and authority, then the large result is stored in the dispatch project and
/// answered as its envelope; a success latches no lease. The handler was given the scope's
/// session and dispatch project, not the caller's own project.
#[test]
fn a_native_call_runs_the_op_first_then_after_then_offload_in_the_dispatch_project() {
    let hub = Hub::start();
    let (result, gateway) = hub.runtime.block_on(async {
        let worker = Worker::new([allow("large_tool"), after_ran()]);
        let gateway = Gateway::new(&worker, &hub.pool, None);
        (gateway.call("large_tool").await, gateway)
    });
    let result = result.expect("the caller session resolves");
    let after = gateway
        .script
        .requests()
        .get(1)
        .cloned()
        .unwrap_or(Json::Null);
    assert_eq!(
        (
            gateway.script.log(),
            gateway.script.phases(),
            (
                after["final"]["tool_name"].clone(),
                after["effective_session_id"].clone(),
                after["project_id"].clone(),
                after["dispatch_project_id"].clone(),
                after["authority"].clone(),
                after["result_type"].clone(),
                after["result"] == normalized_large_success(),
            ),
            offloaded(&result),
            hub.stored(),
            gateway.script.handed(),
            gateway
                .seen()
                .first()
                .map(|seen| (seen.served, seen.enforce, seen.offload)),
        ),
        (
            [
                "frame",
                "dispatch large_tool",
                "complete",
                "frame",
                "completed"
            ]
            .map(String::from)
            .to_vec(),
            vec!["before".to_owned(), "after".to_owned()],
            (
                json!("large_tool"),
                json!(SESSION),
                json!(PROJECT),
                json!(DISPATCH_PROJECT),
                authority().to_wire(),
                json!("dict"),
                true,
            ),
            true,
            vec![(
                DISPATCH_PROJECT.to_owned(),
                Some(SESSION.to_owned()),
                SERVER.to_owned(),
                "large_tool".to_owned(),
            )],
            vec![(Some(SESSION.to_owned()), Some(DISPATCH_PROJECT.to_owned()))],
            Some((Served::RestCall, true, true)),
        )
    );
}

/// Only the public config reads are stored under the global project: the large result of
/// another tool without a dispatch project is answered as an envelope that names no row.
#[test]
fn a_large_result_without_a_dispatch_project_is_not_stored() {
    let hub = Hub::start();
    let result = hub.runtime.block_on(async {
        let Step::Result(mut decided) = allow("large_tool") else {
            unreachable!("allow is a result");
        };
        decided["dispatch_project_id"] = Json::Null;
        let worker = Worker::new([Step::Result(decided), after_ran()]);
        Gateway::new(&worker, &hub.pool, None)
            .call("large_tool")
            .await
    });
    let result = result.expect("the caller session resolves");
    assert_eq!(
        (&result["offloaded"], &result["result_id"], hub.stored()),
        (&json!(true), &Json::Null, vec![])
    );
}

/// A large result Python classifies failed runs the after phase and stays inline, with
/// nothing stored. An argument refusal carrying a schema runs the after phase, stays
/// inline, and latches its lease once, after completion has answered.
#[test]
fn a_failed_result_stays_inline_and_an_invalid_call_latches_once_after_completion() {
    let hub = Hub::start();
    let (failed, failed_phases, invalid, invalid_log) = hub.runtime.block_on(async {
        let worker = Worker::new([allow("failing_tool"), after_ran()]);
        let gateway = Gateway::new(&worker, &hub.pool, None);
        let failed = gateway.call("failing_tool").await;
        let failed_phases = gateway.script.phases();
        let worker = Worker::new([allow("refusing_tool"), after_ran()]);
        let gateway = Gateway::new(&worker, &hub.pool, None);
        let invalid = gateway.call("refusing_tool").await;
        (failed, failed_phases, invalid, gateway.script.log())
    });
    assert_eq!(
        (
            failed,
            failed_phases,
            invalid
                .as_ref()
                .and_then(|result| error_code(result).map(str::to_owned)),
            invalid_log,
            hub.stored(),
        ),
        (
            Some(large_failure()),
            vec!["before".to_owned(), "after".to_owned()],
            Some("INVALID_ARGUMENTS".to_owned()),
            [
                "frame".to_owned(),
                "dispatch refusing_tool".to_owned(),
                "complete".to_owned(),
                "frame".to_owned(),
                "completed".to_owned(),
                format!("lease {SERVER}:refusing_tool"),
            ]
            .to_vec(),
            Vec::new(),
        )
    );
}

/// An in-process call carries a daemon-owned scope whose pair is the step's and whose
/// dispatch project is the step's project, takes no op, passes the dispatched-pair check
/// and is never offloaded, however large its result.
#[test]
fn an_in_process_call_carries_a_daemon_owned_scope_takes_no_op_and_never_offloads() {
    let hub = Hub::start();
    let (result, gateway) = hub.runtime.block_on(async {
        let worker = Worker::new([]);
        let gateway = Gateway::new(&worker, &hub.pool, None);
        (gateway.in_process("large_tool").await, gateway)
    });
    assert_eq!(
        (
            result,
            gateway.script.phases(),
            gateway.seen(),
            gateway.script.handed(),
            hub.stored(),
            gateway.script.leases.load(Ordering::SeqCst),
        ),
        (
            normalized_large_success(),
            Vec::<String>::new(),
            vec![Seen {
                served: Served::InProcess,
                class: AuthorityClass::DaemonOwned,
                session_id: Some(SESSION.into()),
                project_id: Some(PROJECT.into()),
                dispatch_project_id: Some(PROJECT.into()),
                dispatched_pair: (Some(SESSION.into()), Some(PROJECT.into())),
                enforce: false,
                offload: false,
            }],
            vec![(Some(SESSION.to_owned()), Some(PROJECT.to_owned()))],
            Vec::new(),
            0,
        )
    );
}

/// An in-process call is daemon-owned work, so its handler is given no principal, even when
/// an API key launched the step. The typed caller retains the launcher scope.
#[test]
fn an_in_process_call_gives_its_handler_the_launcher_scope() {
    let hub = Hub::start();
    let (principals, callers) = hub.runtime.block_on(async {
        let worker = Worker::new([]);
        let gateway = Gateway::new(&worker, &hub.pool, None);
        assert_eq!(
            gateway.in_process("large_tool").await,
            normalized_large_success(),
        );
        for launcher in [LauncherScope::unbound(), LauncherScope::bound(None)] {
            let authority = DaemonOwnedAuthority::from_caller(&Caller::DaemonOwned {
                pipeline_execution_id: Some("pipeline-in-process".into()),
                launcher,
            })
            .expect("daemon-owned authority");
            assert_eq!(
                gateway.in_process_as("large_tool", authority).await,
                normalized_large_success(),
            );
        }
        (gateway.script.principals(), gateway.script.callers())
    });
    assert_eq!(principals, [None, None, None]);
    assert_eq!(
        callers,
        [
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::bound(Some("4e000000-0000-4000-8000-000000000001".into())),
            }),
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            }),
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::bound(None),
            }),
        ],
    );
}

/// An in-process call whose handler reports another session answers
/// `DISPATCH_SCOPE_MISMATCH`, with nothing stored and no op.
#[test]
fn an_in_process_call_whose_handler_reports_another_session_answers_scope_mismatch() {
    let hub = Hub::start();
    let (result, phases) = hub.runtime.block_on(async {
        let worker = Worker::new([]);
        let gateway = Gateway::new(&worker, &hub.pool, Some((OTHER_SESSION, PROJECT)));
        (
            gateway.in_process("large_tool").await,
            gateway.script.phases(),
        )
    });
    assert_eq!(
        (error_code(&result), phases, hub.stored()),
        (
            Some("DISPATCH_SCOPE_MISMATCH"),
            Vec::<String>::new(),
            Vec::new()
        )
    );
}

/// A dispatched pair that differs from the scope in session, in dispatch project, or that
/// names the scope's project instead of its dispatch project answers
/// `DISPATCH_SCOPE_MISMATCH`: no after phase runs, nothing is stored and, for an argument
/// refusal carrying a schema, no lease is written. The handler ran once each time.
#[test]
fn a_dispatched_pair_other_than_the_scope_answers_scope_mismatch_and_completes_nothing() {
    let hub = Hub::start();
    let cases = [
        ("large_tool", (OTHER_SESSION, DISPATCH_PROJECT)),
        ("large_tool", (SESSION, OTHER_PROJECT)),
        ("large_tool", (SESSION, PROJECT)),
        ("refusing_tool", (OTHER_SESSION, DISPATCH_PROJECT)),
    ];
    let observed: Vec<_> = hub.runtime.block_on(async {
        let mut observed = Vec::new();
        for (tool, tamper) in cases {
            let worker = Worker::new([allow(tool), after_ran()]);
            let gateway = Gateway::new(&worker, &hub.pool, Some(tamper));
            let result = gateway.call(tool).await;
            observed.push((
                result
                    .as_ref()
                    .and_then(|result| error_code(result).map(str::to_owned)),
                gateway.script.phases(),
                gateway.script.dispatches.load(Ordering::SeqCst),
                gateway.script.leases.load(Ordering::SeqCst),
            ));
        }
        observed
    });
    let mismatch = (
        Some("DISPATCH_SCOPE_MISMATCH".to_owned()),
        vec!["before".to_owned()],
        1,
        0,
    );
    assert_eq!(
        (observed, hub.stored()),
        (vec![mismatch; cases.len()], Vec::new())
    );
}

/// A call Python's own argument check refuses before dispatch, and a call the policy
/// denies, reach no completion: no after phase and nothing stored.
#[test]
fn a_call_that_is_not_dispatched_completes_nothing() {
    let hub = Hub::start();
    let deny = json!({
        "decision": "deny",
        "payload": {"success": false, "error": "blocked by a synthetic rule"},
    });
    let observed = hub.runtime.block_on(async {
        let mut observed = Vec::new();
        for (tool, step) in [
            ("ranged_tool", allow("ranged_tool")),
            ("large_tool", Step::Result(deny.clone())),
        ] {
            let worker = Worker::new([step]);
            let gateway = Gateway::new(&worker, &hub.pool, None);
            let result = gateway.call(tool).await;
            observed.push((
                result.is_some(),
                gateway.script.phases(),
                gateway.seen().len(),
                gateway.script.dispatches.load(Ordering::SeqCst),
            ));
        }
        observed
    });
    assert_eq!(
        (observed, hub.stored()),
        (
            vec![
                (true, vec!["before".to_owned()], 0, 0),
                (true, vec!["before".to_owned()], 0, 0),
            ],
            Vec::new()
        )
    );
}

/// An after phase whose reply is lost, one whose tracker failed, and one the op refused
/// each keep the result: it is still offloaded, and the handler ran once.
#[test]
fn an_after_phase_or_tracker_failure_keeps_the_result_with_no_redispatch() {
    let hub = Hub::start();
    let failures = [
        Step::Lost,
        Step::Result(json!({"after_ran": true, "tracked": false, "after_error": "tracker failed"})),
        Step::Result(
            json!({"after_ran": false, "tracked": false, "refused": "caller_authority_missing"}),
        ),
    ];
    let observed: Vec<_> = hub.runtime.block_on(async {
        let mut observed = Vec::new();
        for failure in failures {
            let worker = Worker::new([allow("large_tool"), failure]);
            let gateway = Gateway::new(&worker, &hub.pool, None);
            let result = gateway.call("large_tool").await;
            observed.push((
                result.as_ref().is_some_and(offloaded),
                gateway.script.phases(),
                gateway.script.dispatches.load(Ordering::SeqCst),
            ));
        }
        observed
    });
    let kept = (true, vec!["before".to_owned(), "after".to_owned()], 1);
    assert_eq!(
        (observed, hub.stored().len()),
        (vec![kept.clone(), kept.clone(), kept], 3)
    );
}

/// A pool bound to a lease epoch stores a large result while the hub holds that epoch. Once the
/// hub holds a later one the same call stores nothing and answers the store-failure envelope:
/// offloaded, with no stored characters and no retrieval.
#[test]
fn a_store_under_a_stale_epoch_writes_nothing_and_answers_the_store_failure_envelope() {
    let hub = Hub::start();
    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    let observed: Vec<_> = [1, 2]
        .into_iter()
        .map(|held| {
            hub.hold_epoch(held);
            let result = hub.runtime.block_on(async {
                let worker = Worker::new([allow("large_tool"), after_ran()]);
                let gateway = Gateway::new(&worker, &hub.pool, None);
                gateway.call("large_tool").await
            });
            let result = result.expect("the caller session resolves");
            (
                result["offloaded"].clone(),
                result["retrieval_available"].clone(),
                result["stored_chars"] == json!(0),
                result.get("result_id").is_some(),
                hub.stored().len(),
            )
        })
        .collect();
    assert_eq!(
        observed,
        [
            (json!(true), json!(true), false, true, 1),
            (json!(true), json!(false), true, false, 1),
        ]
    );
}
