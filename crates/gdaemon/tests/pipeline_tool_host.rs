//! The tool host of pipeline `mcp` steps over a call entry with synthetic native tools.
//!
//! Every case seeds a run on an isolated migrated database and fails when `DATABASE_URL` is
//! unset. The host checks the run, the launcher and the caller session before it calls; a
//! refused call dispatches nothing. A dispatched call carries the launcher's scope and the
//! verified run fact, its arguments filled as the tool proxy fills them, and its reply comes
//! back unchanged.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::admission::Caller;
use gobby_core::mcp::{
    LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::cancel::{CallEntry, Registry, Upstream};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::pipeline_host::{LauncherUnread, PipelineToolHost, RunLaunchers};
use gobby_pipelines::executor::{ToolCall, ToolCallFailure, ToolHost, ToolReply};
use gobby_pipelines::runs::RunControl;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

use super::pipeline_wait_host::{FIRST, Fixture, PROJECT};

#[path = "pipeline_tool_host/runtime.rs"]
mod runtime;

/// The synthetic server of the step tools.
const SERVER: &str = "fixture-step-tools";
/// The server whose two tools spawn an agent.
const SPAWNING: &str = "gobby-agents";
/// The argument naming a spawned agent's parent session.
const PARENT: &str = "parent_session_id";
/// A project no run of the fixture's session belongs to.
const ELSEWHERE: Uuid = Uuid::from_u128(0x7b01);
/// The user of the launching API key.
const LAUNCHING_USER: &str = "7b000000-0000-4000-8000-000000000001";

/// The fixed texts of the host's own refusals.
const NO_STEP: &str = "pipeline tool call refused: the call has no step";
const NOT_RUNNING: &str = "pipeline tool call refused: the step is not running in its run";
const RUN_UNREAD: &str = "pipeline tool call refused: the run could not be read";
const LAUNCHER_UNREAD: &str = "pipeline tool call refused: the run's launcher could not be read";
const SESSION_UNREAD: &str = "pipeline tool call refused: the caller session could not be read";

// ---------------------------------------------------------------------------------------
// The gateway fixture.

/// One call a fixture tool handled.
#[derive(Clone)]
struct Seen {
    tool: &'static str,
    session_id: Option<String>,
    project_id: Option<String>,
    caller: Option<ToolCaller>,
    arguments: Value,
}

/// What the fixture tools and policy share.
#[derive(Default)]
pub(crate) struct Shared {
    seen: Mutex<Vec<Seen>>,
    policy_calls: AtomicUsize,
    control: OnceLock<Weak<RunControl>>,
    cancels_answered: AtomicUsize,
    hold_started: Notify,
    release_hold: Notify,
}

impl Shared {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("the seen calls").clone()
    }
}

/// A tool that notes its call and answers `answer`.
fn tool(
    shared: &Arc<Shared>,
    name: &'static str,
    schema: Value,
    answer: fn(&Value) -> Value,
) -> ToolDefinition {
    let shared = Arc::clone(shared);
    ToolDefinition::from_input_schema(
        name,
        "Fixture tool",
        schema,
        move |ctx: ToolContext, arguments: Value| {
            let reply = answer(&arguments);
            shared.seen.lock().expect("the seen calls").push(Seen {
                tool: name,
                session_id: ctx.session_id,
                project_id: ctx.project_id,
                caller: ctx.caller,
                arguments,
            });
            async move { Ok(reply) }
        },
    )
}

/// An object schema with untyped `properties`; the gateway refuses any other key.
fn taking(properties: &[&str]) -> Value {
    let properties: Map<String, Value> = properties
        .iter()
        .map(|name| ((*name).to_owned(), json!({})))
        .collect();
    json!({"type": "object", "properties": properties})
}

fn succeeds(_: &Value) -> Value {
    json!({"success": true, "answer": "fixture-answer"})
}

/// The reply of a call that [`succeeds`]: the gateway drops a true `success`.
fn answered() -> Value {
    json!({"answer": "fixture-answer"})
}

/// `echo` answers success, `needs_ids` requires a session and a project argument, and
/// `refusing` answers a forbidden refusal.
struct StepTools(Arc<Shared>);

impl ToolFamily for StepTools {
    fn server(&self) -> ToolServer {
        let mut needs_ids = taking(&["session_id", "project_id"]);
        needs_ids["required"] = json!(["session_id", "project_id"]);
        ToolServer::new(
            SERVER,
            "Fixture step tools",
            vec![
                tool(&self.0, "echo", taking(&["k"]), succeeds),
                self.cancel_own_run(),
                self.hold(),
                tool(&self.0, "needs_ids", needs_ids, succeeds),
                tool(
                    &self.0,
                    "refusing",
                    taking(&["k"]),
                    |_| json!({"success": false, "error": "fixture refusal", "code": "forbidden"}),
                ),
            ],
        )
    }
}

impl StepTools {
    fn hold(&self) -> ToolDefinition {
        let shared = Arc::clone(&self.0);
        ToolDefinition::from_input_schema(
            "hold",
            "Fixture lease boundary",
            taking(&[]),
            move |_: ToolContext, _: Value| {
                let shared = Arc::clone(&shared);
                async move {
                    shared.hold_started.notify_one();
                    shared.release_hold.notified().await;
                    Ok(answered())
                }
            },
        )
    }

    fn cancel_own_run(&self) -> ToolDefinition {
        let shared = Arc::clone(&self.0);
        ToolDefinition::from_input_schema(
            "cancel_own_run",
            "Fixture inline cancellation",
            taking(&[]),
            move |ctx: ToolContext, _: Value| {
                let shared = Arc::clone(&shared);
                async move {
                    let Some(ToolCaller::DaemonOwned {
                        launcher:
                            LauncherScope::Bound {
                                run_fact: Some(run),
                                ..
                            },
                    }) = ctx.caller
                    else {
                        panic!("cancellation must run inline with a verified execution");
                    };
                    let id = run.run_id().parse::<Uuid>().expect("UUID execution fact");
                    let control = shared
                        .control
                        .get()
                        .and_then(Weak::upgrade)
                        .expect("the fixture owns one controller");
                    let result = control.cancel(id, None).await.expect("cancel reply");
                    assert_eq!(result["success"], true);
                    shared.cancels_answered.fetch_add(1, Ordering::SeqCst);
                    Ok(result)
                }
            },
        )
    }
}

/// The two tools that spawn an agent.
struct SpawningTools(Arc<Shared>);

impl ToolFamily for SpawningTools {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            SPAWNING,
            "Fixture spawning tools",
            vec![
                tool(&self.0, "spawn_agent", taking(&[PARENT]), succeeds),
                tool(&self.0, "evaluate_spawn", taking(&[PARENT]), succeeds),
            ],
        )
    }
}

/// A policy that allows every call and counts the calls it is asked about.
pub(crate) struct CountingPolicy(pub(crate) Arc<Shared>);

impl PreDispatch for CountingPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        self.0.policy_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

/// No call names a caller session reference.
pub(crate) struct NoSessions;

impl CallerSessions for NoSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async { None })
    }
}

/// No fixture tool is sent upstream.
pub(crate) struct NoUpstream;

impl Upstream for NoUpstream {
    fn send<'a>(
        &'a self,
        _inbound: &'a Parts,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        Box::pin(async { json!({"success": false, "error": "no fixture tool is upstream"}) })
    }
}

/// Answers each run's launcher from `answer`, noting the runs asked about.
pub(crate) struct Launchers {
    answer: Option<Caller>,
    asked: Mutex<Vec<Uuid>>,
}

impl Launchers {
    pub(crate) fn new(answer: Option<Caller>) -> Self {
        Self {
            answer,
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl RunLaunchers for Launchers {
    fn launcher(
        &self,
        execution_id: Uuid,
        _: Uuid,
    ) -> BoxFut<'_, Result<LauncherScope, LauncherUnread>> {
        self.asked
            .lock()
            .expect("the asked runs")
            .push(execution_id);
        let answer = match self
            .answer
            .as_ref()
            .map(|caller| Caller::daemon_owned(Some(caller), None, None))
        {
            Some(Caller::DaemonOwned { launcher, .. }) => Ok(launcher),
            _ => Err(LauncherUnread),
        };
        Box::pin(async move { answer })
    }
}

/// An API key of [`LAUNCHING_USER`].
pub(crate) fn api_key_launcher() -> Caller {
    Caller::ApiKey {
        user_id: LAUNCHING_USER.into(),
        machine_id: "7b000000-0000-4000-8000-000000000002".into(),
        key_id: "fixture-key".into(),
    }
}

/// A host over a call entry with the fixture tools, every one Native.
struct Gateway {
    host: PipelineToolHost,
    shared: Arc<Shared>,
    launchers: Arc<Launchers>,
}

impl Gateway {
    fn new(fx: &Fixture, launcher: Option<Caller>) -> Self {
        let (entry, shared) = Self::entry();
        let launchers = Arc::new(Launchers::new(launcher));
        let host = PipelineToolHost::new(
            entry,
            Arc::clone(&fx.pool),
            Arc::clone(&launchers) as Arc<dyn RunLaunchers>,
        );
        Self {
            host,
            shared,
            launchers,
        }
    }

    fn entry() -> (Arc<CallEntry>, Arc<Shared>) {
        let shared = Arc::new(Shared::default());
        let registry = ToolRegistry::new(vec![
            Box::new(StepTools(Arc::clone(&shared))) as Box<dyn ToolFamily>,
            Box::new(SpawningTools(Arc::clone(&shared))),
        ])
        .expect("the fixture families compose");
        let entries = [
            (SERVER, "echo"),
            (SERVER, "cancel_own_run"),
            (SERVER, "hold"),
            (SERVER, "needs_ids"),
            (SERVER, "refusing"),
            (SPAWNING, "spawn_agent"),
            (SPAWNING, "evaluate_spawn"),
        ]
        .map(|(server, tool)| (ToolKey::new(server, tool), Backend::Native));
        let policy = Arc::new(CountingPolicy(Arc::clone(&shared))) as Arc<dyn PreDispatch>;
        let table = BackendTable::new(entries, Some(policy)).expect("Native entries with a policy");
        let entry = Arc::new(CallEntry::new(
            Arc::new(NativeTools::new(registry, table, Arc::new(NoSessions))),
            Arc::new(Registry::new()),
            Arc::new(NoUpstream),
        ));
        (entry, shared)
    }

    fn call(&self, fx: &Fixture, call: ToolCall) -> Result<ToolReply, ToolCallFailure> {
        fx.run(self.host.call(call))
    }

    fn dispatches(&self) -> usize {
        self.shared.seen().len()
    }
}

// ---------------------------------------------------------------------------------------
// Runs.

/// A run in `project` with one step row of `status`: the execution and the step row.
fn run_in(fx: &Fixture, project: Uuid, status: &str) -> (Uuid, i32) {
    let execution = Uuid::new_v4();
    fx.query(
        "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status)
         VALUES ($1, 'synthetic-tool-run', $2, 'running')",
        &[&execution, &project],
    );
    let row = fx.query(
        "INSERT INTO step_executions (execution_id, step_id, status)
         VALUES ($1, 'synthetic-step', $2) RETURNING id",
        &[&execution, &status],
    );
    (execution, row[0].get(0))
}

/// A running step of a run in [`PROJECT`].
pub(crate) fn running(fx: &Fixture) -> (Uuid, i32) {
    run_in(fx, PROJECT, "running")
}

/// A call of `server:tool` from step `row` of `execution` under `session`.
pub(crate) fn call(
    server: &str,
    tool: &str,
    arguments: Value,
    (execution, row): (Uuid, i32),
    session: Option<Uuid>,
) -> ToolCall {
    ToolCall {
        server: server.into(),
        tool: tool.into(),
        arguments: match arguments {
            Value::Object(fields) => fields,
            _ => Map::new(),
        },
        project_id: PROJECT,
        execution_id: execution,
        step_execution_id: Some(row),
        session_id: session,
        launcher: LauncherScope::unbound(),
    }
}

fn failed(text: &str) -> Result<ToolReply, ToolCallFailure> {
    Err(ToolCallFailure::Failed(text.to_owned()))
}

fn value(reply: Value) -> Result<ToolReply, ToolCallFailure> {
    Ok(ToolReply::Value(reply))
}

// ---------------------------------------------------------------------------------------
// Dispatch.

#[test]
fn a_running_step_calls_once_under_the_launchers_scope_and_run_fact() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let step = running(&fx);
    let reply = gateway.call(
        &fx,
        call(SERVER, "echo", json!({"k": "v"}), step, Some(FIRST)),
    );
    assert_eq!(reply, value(answered()));
    let seen = gateway.shared.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].tool, "echo");
    assert_eq!(
        seen[0].session_id.as_deref(),
        Some(FIRST.to_string().as_str())
    );
    assert_eq!(
        seen[0].project_id.as_deref(),
        Some(PROJECT.to_string().as_str())
    );
    assert_eq!(seen[0].arguments, json!({"k": "v"}));
    let Some(ToolCaller::DaemonOwned { launcher }) = &seen[0].caller else {
        panic!("the call runs daemon-owned");
    };
    let LauncherScope::Bound { user_id, run_fact } = launcher else {
        panic!("an API key launcher binds its user");
    };
    assert_eq!(user_id.as_deref(), Some(LAUNCHING_USER));
    let fact = run_fact
        .as_ref()
        .expect("the call carries the verified run fact");
    assert_eq!(fact.run_id(), step.0.to_string());
    assert_eq!(fact.step_row_id(), i64::from(step.1));
    assert_eq!(fact.project_id(), PROJECT.to_string());
    assert_eq!(*gateway.launchers.asked.lock().unwrap(), vec![step.0]);
    // A daemon-owned call takes no policy pass.
    assert_eq!(gateway.shared.policy_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_refusal_reply_comes_back_unchanged() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let reply = gateway.call(
        &fx,
        call(SERVER, "refusing", json!({}), running(&fx), Some(FIRST)),
    );
    assert_eq!(
        reply,
        value(json!({"success": false, "error": "fixture refusal", "code": "forbidden"}))
    );
    assert_eq!(gateway.dispatches(), 1);
}

#[test]
fn a_tool_not_served_in_process_answers_the_gateway_failure() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let reply = gateway.call(
        &fx,
        call(
            "fixture-elsewhere",
            "remote",
            json!({}),
            running(&fx),
            Some(FIRST),
        ),
    );
    assert_eq!(
        reply,
        value(json!({
            "success": false,
            "error": "fixture-elsewhere:remote is not served in process",
        }))
    );
    assert_eq!(gateway.dispatches(), 0);
}

// ---------------------------------------------------------------------------------------
// Refusals before any call.

#[test]
fn a_call_without_a_step_row_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let mut no_step = call(SERVER, "echo", json!({}), running(&fx), Some(FIRST));
    no_step.step_execution_id = None;
    assert_eq!(gateway.call(&fx, no_step), failed(NO_STEP));
    assert_eq!(gateway.dispatches(), 0);
}

#[test]
fn a_step_that_is_not_running_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    for status in ["pending", "completed", "failed"] {
        let step = run_in(&fx, PROJECT, status);
        let reply = gateway.call(&fx, call(SERVER, "echo", json!({}), step, Some(FIRST)));
        assert_eq!(reply, failed(NOT_RUNNING), "{status}");
    }
    assert_eq!(gateway.dispatches(), 0);
}

#[test]
fn a_step_row_of_another_run_or_none_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let (execution, _) = running(&fx);
    let (_, other_row) = running(&fx);
    for row in [other_row, i32::MAX] {
        let reply = gateway.call(
            &fx,
            call(SERVER, "echo", json!({}), (execution, row), Some(FIRST)),
        );
        assert_eq!(reply, failed(NOT_RUNNING), "{row}");
    }
    assert_eq!(gateway.dispatches(), 0);
}

#[test]
fn a_run_in_another_project_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    fx.sql(&format!(
        "INSERT INTO projects (id, name) VALUES ('{ELSEWHERE}', 'tool-host-elsewhere');"
    ));
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let step = run_in(&fx, ELSEWHERE, "running");
    let reply = gateway.call(&fx, call(SERVER, "echo", json!({}), step, Some(FIRST)));
    assert_eq!(reply, failed(NOT_RUNNING));
    assert_eq!(gateway.dispatches(), 0);
}

#[test]
fn a_run_read_that_fails_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let step = running(&fx);
    fx.sql("ALTER TABLE step_executions RENAME TO step_executions_unreadable;");
    let reply = gateway.call(&fx, call(SERVER, "echo", json!({}), step, Some(FIRST)));
    assert_eq!(reply, failed(RUN_UNREAD));
    assert_eq!(gateway.dispatches(), 0);
}

#[test]
fn a_launcher_that_cannot_be_read_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, None);
    let step = running(&fx);
    let reply = gateway.call(&fx, call(SERVER, "echo", json!({}), step, Some(FIRST)));
    assert_eq!(reply, failed(LAUNCHER_UNREAD));
    assert_eq!(*gateway.launchers.asked.lock().unwrap(), vec![step.0]);
    assert_eq!(gateway.dispatches(), 0);
}

// ---------------------------------------------------------------------------------------
// The caller session.

#[test]
fn an_unknown_session_is_unresolved_only_for_agent_spawns() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let unknown = Some(Uuid::from_u128(0x7b02));
    for spawning in ["spawn_agent", "evaluate_spawn"] {
        let reply = gateway.call(
            &fx,
            call(SPAWNING, spawning, json!({}), running(&fx), unknown),
        );
        assert_eq!(reply, Err(ToolCallFailure::CallerUnresolved), "{spawning}");
    }
    assert_eq!(gateway.dispatches(), 0);
    let reply = gateway.call(&fx, call(SERVER, "echo", json!({}), running(&fx), unknown));
    assert_eq!(reply, value(answered()));
    let seen = gateway.shared.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].session_id, None);
}

#[test]
fn other_spellings_of_a_spawning_tool_are_not_served() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let unknown = Some(Uuid::from_u128(0x7b03));
    for (server, tool) in [
        ("gobby_agents", "spawn_agent"),
        ("Gobby-Agents", "spawn_agent"),
        ("agents", "spawn_agent"),
        (" gobby-agents", "spawn_agent"),
        (SPAWNING, "Spawn_Agent"),
        (SPAWNING, "spawn-agent"),
    ] {
        let reply = gateway.call(&fx, call(server, tool, json!({}), running(&fx), unknown));
        assert_eq!(
            reply,
            value(json!({
                "success": false,
                "error": format!("{server}:{tool} is not served in process"),
            })),
            "{server}:{tool}"
        );
    }
    assert_eq!(gateway.dispatches(), 0);
}

#[test]
fn a_session_read_that_fails_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let steps = [running(&fx), running(&fx)];
    fx.sql("ALTER TABLE sessions RENAME TO sessions_unreadable;");
    for ((server, tool), step) in [(SPAWNING, "spawn_agent"), (SERVER, "echo")]
        .into_iter()
        .zip(steps)
    {
        let reply = gateway.call(&fx, call(server, tool, json!({}), step, Some(FIRST)));
        assert_eq!(reply, failed(SESSION_UNREAD), "{tool}");
    }
    assert_eq!(gateway.dispatches(), 0);
}

// ---------------------------------------------------------------------------------------
// Argument fills.

/// The arguments the tool saw for one call.
fn seen_arguments(
    fx: &Fixture,
    gateway: &Gateway,
    server: &str,
    tool: &str,
    arguments: Value,
    session: Option<Uuid>,
) -> Value {
    let before = gateway.dispatches();
    let reply = gateway.call(fx, call(server, tool, arguments, running(fx), session));
    assert_eq!(reply, value(answered()), "{tool}");
    let seen = gateway.shared.seen();
    assert_eq!(seen.len(), before + 1, "{tool}");
    seen[before].arguments.clone()
}

#[test]
fn a_spawn_fills_a_missing_or_falsy_parent_session() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let first = FIRST.to_string();
    for spawning in ["spawn_agent", "evaluate_spawn"] {
        for given in [
            json!({}),
            json!({"parent_session_id": ""}),
            json!({"parent_session_id": null}),
        ] {
            let seen = seen_arguments(&fx, &gateway, SPAWNING, spawning, given, Some(FIRST));
            assert_eq!(seen, json!({"parent_session_id": first}), "{spawning}");
        }
        let kept = json!({"parent_session_id": "fixture-parent"});
        let seen = seen_arguments(&fx, &gateway, SPAWNING, spawning, kept.clone(), Some(FIRST));
        assert_eq!(seen, kept, "{spawning}");
        // With no session there is nothing to fill.
        let seen = seen_arguments(&fx, &gateway, SPAWNING, spawning, json!({}), None);
        assert_eq!(seen, json!({}), "{spawning}");
    }
}

#[test]
fn a_required_session_and_project_fill_only_when_absent() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let seen = seen_arguments(&fx, &gateway, SERVER, "needs_ids", json!({}), Some(FIRST));
    assert_eq!(
        seen,
        json!({"session_id": FIRST.to_string(), "project_id": PROJECT.to_string()})
    );
    let given = json!({"session_id": null, "project_id": "fixture-project"});
    let seen = seen_arguments(
        &fx,
        &gateway,
        SERVER,
        "needs_ids",
        given.clone(),
        Some(FIRST),
    );
    assert_eq!(seen, given);
    // A tool whose schema requires neither gets neither.
    let seen = seen_arguments(&fx, &gateway, SERVER, "echo", json!({}), Some(FIRST));
    assert_eq!(seen, json!({}));
    // Neither does a spawning tool, whose schema requires neither.
    let seen = seen_arguments(
        &fx,
        &gateway,
        SPAWNING,
        "spawn_agent",
        json!({}),
        Some(FIRST),
    );
    assert_eq!(seen, json!({"parent_session_id": FIRST.to_string()}));
}

#[test]
fn a_required_project_fills_without_a_session() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let given = json!({"session_id": "fixture-session"});
    let seen = seen_arguments(&fx, &gateway, SERVER, "needs_ids", given, None);
    assert_eq!(
        seen,
        json!({"session_id": "fixture-session", "project_id": PROJECT.to_string()})
    );
}

// ---------------------------------------------------------------------------------------
// Logs.

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// No type of the host implements `Debug`, so the log is the only way out.
#[test]
fn logs_never_contain_arguments_or_replies() {
    let Some(fx) = Fixture::new() else { return };
    let gateway = Gateway::new(&fx, Some(api_key_launcher()));
    let logs = Logs::default();
    let writer = logs.clone();
    // Only the workspace's own lines: the database driver's lines carry bound parameters.
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish()
        .with(filter_fn(|line| line.target().starts_with("gobby")));
    // A second live dispatcher makes every callsite cache rebuild ask this capture too.
    let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let replies = {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let steps = [running(&fx), running(&fx)];
        [
            gateway.call(
                &fx,
                call(
                    SERVER,
                    "echo",
                    json!({"k": "secret-argument"}),
                    steps[0],
                    Some(FIRST),
                ),
            ),
            gateway.call(
                &fx,
                call(
                    SERVER,
                    "refusing",
                    json!({"k": "secret-refused"}),
                    steps[1],
                    Some(FIRST),
                ),
            ),
        ]
    };
    assert!(replies.iter().all(Result::is_ok));
    assert_eq!(gateway.dispatches(), 2);
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).expect("UTF-8 logs");
    assert!(!logs.contains("secret-"), "{logs}");
    assert!(!logs.contains("fixture-answer"), "{logs}");
    assert!(!logs.contains("fixture refusal"), "{logs}");
}
