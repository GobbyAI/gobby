//! Run control: run, resume, cancel, fail and subscribe, against
//! `src/gobby/mcp_proxy/tools/workflows/_pipeline_execution.py` and the recorded `control`,
//! `resume` and `success` cases of `tests/contracts/pipeline_execution/runtime.json`.

mod executor_support;

#[path = "runs/recovery.rs"]
mod recovery;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::mcp::LauncherScope;
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_pipelines::executions::{
    CompletionSubscriberStore, CreateExecution, ExecutionFilter, ExecutionStatus, StepStatus,
};
use gobby_pipelines::executor::{
    BoxFuture, MemoryWrite, ToolCall, ToolCallFailure, ToolHost, ToolReply,
};
use gobby_pipelines::http::executions::PipelineExecutions;
use gobby_pipelines::runs::{
    ChildRun, MachineOwner, ResumeRequest, RunControl, RunHost, RunPorts, RunRequest, fail,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

use executor_support::{
    CALLER, Delivery, Fixture, LIVE_CHILD, Loader, Log, MACHINE, ORIGIN, PROJECT, Runner, Sessions,
    USER, exit, object, pipeline,
};

const NAME: &str = "synthetic-alpha";
const AGENT: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0031);
const FOREIGN: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0032);
const LATE: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0033);
const LATE_FOREIGN: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0034);
/// An agent whose kill fails.
const STUBBORN: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0035);
const MEMORY: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0041);

struct Host {
    machine: Option<Uuid>,
    /// The machine of the pipeline's child session.
    child_machine: Option<Uuid>,
    agents: Arc<Mutex<Vec<ChildRun>>>,
    killed: Mutex<Vec<Uuid>>,
}

impl RunHost for Host {
    fn lineage(&self, session: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>> {
        Box::pin(async move { Ok(vec![ORIGIN, session]) })
    }
    fn session_machine(&self, session: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>> {
        let machine = if session == LIVE_CHILD.id {
            self.child_machine
        } else {
            self.machine
        };
        Box::pin(async move { Ok(machine) })
    }
    fn child_runs(&self, session: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>> {
        assert_eq!(session, LIVE_CHILD.id, "only the pipeline's child session");
        let agents = self.agents.lock().unwrap().clone();
        Box::pin(async move { Ok(agents) })
    }
    fn kill(&self, run: Uuid) -> BoxFuture<'_, Result<(), String>> {
        self.killed.lock().unwrap().push(run);
        Box::pin(async move {
            if run == STUBBORN {
                Err("synthetic kill failure".to_owned())
            } else {
                Ok(())
            }
        })
    }
}

/// Owns [`MACHINE`] only.
struct Owner;

impl MachineOwner for Owner {
    fn require_owned(&self, machine: Uuid) -> BoxFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            if machine == MACHINE {
                Ok(())
            } else {
                Err("machine_not_owned")
            }
        })
    }
}

type Act = Arc<dyn Fn(ToolCall) -> BoxFuture<'static, Value> + Send + Sync>;

/// A tool host that acts by tool name and calls every other tool a success.
#[derive(Default)]
struct Tools {
    acts: HashMap<&'static str, Act>,
    launchers: Mutex<Vec<(Uuid, LauncherScope)>>,
    called: Mutex<Vec<String>>,
}

impl ToolHost for Tools {
    fn memory_write<'a>(
        &'a self,
        call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<Option<MemoryWrite>, ToolCallFailure>> {
        let write = match call.tool.as_str() {
            "create" => Some(MemoryWrite { target: None }),
            "update" | "delete" => Some(MemoryWrite {
                target: Some(MEMORY),
            }),
            "unresolved" => {
                return Box::pin(async {
                    Err(ToolCallFailure::Failed("synthetic lookup".to_owned()))
                });
            }
            _ => None,
        };
        Box::pin(async move { Ok(write) })
    }
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolReply, ToolCallFailure>> {
        self.called.lock().unwrap().push(call.tool.clone());
        self.launchers
            .lock()
            .unwrap()
            .push((call.execution_id, call.launcher.clone()));
        let act = self.acts.get(call.tool.as_str()).cloned();
        Box::pin(async move {
            Ok(ToolReply::Value(match act {
                Some(act) => act(call).await,
                None => json!({"success": true}),
            }))
        })
    }
}

fn acting(tool: &'static str, act: Act) -> Arc<Tools> {
    Arc::new(Tools {
        acts: HashMap::from([(tool, act)]),
        ..Tools::default()
    })
}

/// A tool that never answers; the counter rises when its call is dropped.
fn stuck(dropped: Arc<AtomicUsize>) -> Act {
    stuck_until(Arc::new(move || {
        dropped.fetch_add(1, Ordering::SeqCst);
    }))
}

/// A tool that never answers, and what happens when its call is dropped.
fn stuck_until(dropped: Arc<dyn Fn() + Send + Sync>) -> Act {
    struct OnDrop(Arc<dyn Fn() + Send + Sync>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    Arc::new(move |_| {
        let guard = OnDrop(dropped.clone());
        Box::pin(async move {
            let _guard = guard;
            std::future::pending::<Value>().await
        })
    })
}

struct Rig {
    control: Arc<RunControl>,
    host: Arc<Host>,
    sessions: Arc<Sessions>,
    log: Arc<Log>,
}

fn rig_with(
    fx: &Fixture,
    definitions: &[Value],
    runner: Arc<Runner>,
    tools: Arc<Tools>,
    host: Host,
) -> Rig {
    rig_with_events(fx, definitions, runner, tools, host, None)
}

fn rig_with_events(
    fx: &Fixture,
    definitions: &[Value],
    runner: Arc<Runner>,
    tools: Arc<Tools>,
    host: Host,
    events: Option<Arc<executor_support::Events>>,
) -> Rig {
    let loader = Loader::with(definitions);
    let sessions = Arc::new(Sessions {
        found: Some(LIVE_CHILD),
        active: Some(LIVE_CHILD),
        ..Sessions::default()
    });
    let log = Arc::new(Log::default());
    let delivery = Arc::new(Delivery { log: log.clone() });
    let host = Arc::new(host);
    let executor = fx
        .executor(runner, Arc::new(fx.manager()))
        .with_loader(loader.clone())
        .with_sessions(sessions.clone())
        .with_delivery(delivery.clone())
        .with_tool_host(tools);
    let executor = match events {
        Some(events) => executor.with_events(events),
        None => executor,
    };
    let ports = RunPorts {
        machine_id: MACHINE,
        executor,
        loader,
        sessions: sessions.clone(),
        delivery,
        host: host.clone(),
    };
    Rig {
        control: Arc::new(RunControl::new(fx.pool(), ports)),
        host,
        sessions,
        log,
    }
}

fn local() -> Host {
    Host {
        machine: Some(MACHINE),
        child_machine: Some(MACHINE),
        agents: Arc::new(Mutex::new(vec![ChildRun {
            id: AGENT,
            machine_id: MACHINE,
        }])),
        killed: Mutex::default(),
    }
}

fn rig(fx: &Fixture, definition: Value, runner: Arc<Runner>, tools: Arc<Tools>) -> Rig {
    rig_with(fx, &[definition], runner, tools, local())
}

fn steps(name: &str, steps: Value) -> Value {
    pipeline(json!({"name": name, "steps": steps}))
}

fn tool_step(id: &str, tool: &str) -> Value {
    json!({"id": id, "mcp": {"server": "synthetic", "tool": tool}})
}

fn launch() -> RunRequest {
    RunRequest {
        name: NAME.to_owned(),
        inputs: object(json!({})),
        project_id: PROJECT,
        session_id: Some(CALLER),
        continuation_prompt: None,
        launcher: LauncherScope::unbound(),
    }
}

fn resume(execution_id: Uuid) -> ResumeRequest {
    ResumeRequest {
        execution_id,
        project_id: PROJECT,
        session_id: Some(CALLER),
        from_step: None,
        launcher: LauncherScope::unbound(),
    }
}

fn id_of(reply: &Value) -> Uuid {
    reply["execution_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no execution id in {reply}"))
        .parse()
        .expect("execution id")
}

/// Drives the runtime until `done`, for at most ten seconds.
fn until(fx: &Fixture, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        fx.run(async { tokio::time::sleep(Duration::from_millis(5)).await });
    }
}

fn start(fx: &Fixture, rig: &Rig) -> Uuid {
    let reply = fx.run(rig.control.run(launch())).expect("run");
    assert_eq!(reply["success"], true, "{reply}");
    id_of(&reply)
}

fn finish(fx: &Fixture, rig: &Rig, id: Uuid) -> ExecutionStatus {
    until(fx, "the run to end", || !rig.control.is_active(id));
    fx.execution(id).expect("row").status
}

fn step_states(fx: &Fixture, id: Uuid) -> Vec<(String, StepStatus)> {
    fx.steps(id)
        .into_iter()
        .map(|step| (step.step_id, step.status))
        .collect()
}

fn subscribers(fx: &Fixture, id: Uuid) -> Vec<Uuid> {
    let mut found = fx
        .run(CompletionSubscriberStore::new(fx.pool()).get_completion_subscribers(id))
        .expect("subscribers");
    found.sort_unstable();
    found
}

#[test]
fn a_run_answers_at_once_and_goes_on_in_the_background() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::with(&[("tool one", exit(0, "one", ""))]);
    let definition = steps(NAME, json!([{"id": "one", "exec": "tool one"}]));
    let rig = rig(&fx, definition, runner, Arc::default());
    let mut request = launch();
    request.continuation_prompt = Some("synthetic prompt".to_owned());
    let reply = fx.run(rig.control.run(request)).expect("run");
    let id = id_of(&reply);
    assert_eq!(
        reply,
        json!({
            "success": true,
            "status": "running",
            "execution_id": id.to_string(),
            "message": "Pipeline 'synthetic-alpha' started. You will be notified when it completes.",
        })
    );
    assert_eq!(finish(&fx, &rig, id), ExecutionStatus::Completed);
    let row = fx.execution(id).unwrap();
    assert_eq!(row.continuation_prompt.as_deref(), Some("synthetic prompt"));
    assert!(row.definition_json.is_some());
    assert_eq!(subscribers(&fx, id), vec![CALLER, ORIGIN]);
}

#[test]
fn a_launch_is_refused_before_any_row() {
    let Some(fx) = Fixture::new() else { return };
    let mut disabled = steps("synthetic-off", json!([tool_step("only", "echo")]));
    disabled["enabled"] = json!(false);
    let mut strict = steps("synthetic-strict", json!([tool_step("only", "echo")]));
    strict["strict_inputs"] = json!(true);
    let rig = rig_with(
        &fx,
        &[disabled, strict],
        Runner::new(),
        Arc::default(),
        local(),
    );
    let refused = |name: &str| {
        let mut request = launch();
        request.name = name.to_owned();
        request.inputs = object(json!({"surprise": 1}));
        fx.run(rig.control.run(request)).expect("reply")
    };
    assert_eq!(
        refused("synthetic-none"),
        json!({"success": false, "error": "Pipeline 'synthetic-none' not found"})
    );
    assert_eq!(
        refused("synthetic-off"),
        json!({"success": false, "error": "Pipeline 'synthetic-off' is disabled"})
    );
    let strict = refused("synthetic-strict");
    assert_eq!(strict["success"], false);
    assert!(
        strict["error"].as_str().unwrap().contains("surprise"),
        "{strict}"
    );
    assert_eq!(fx.execution_count(), 0);
}

/// The recorded `resume` case, for an untagged run and for one tagged `runbook`.
#[test]
fn a_failed_run_resumes_from_its_failed_step_whatever_its_tags() {
    for tags in [json!([]), json!(["runbook"])] {
        let Some(fx) = Fixture::new() else { return };
        let mut definition = steps(
            NAME,
            json!([
                {"id": "before", "exec": "tool before"},
                {"id": "retry", "exec": "tool retry"},
                {"id": "after", "exec": "tool after"},
            ]),
        );
        definition["tags"] = tags;
        let failing = Runner::with(&[("tool retry", exit(7, "", "synthetic retry failure"))]);
        let first = rig(&fx, definition.clone(), failing, Arc::default());
        let id = start(&fx, &first);
        assert_eq!(finish(&fx, &first, id), ExecutionStatus::Failed);

        let runner = Runner::new();
        let second = rig(&fx, definition, runner.clone(), Arc::default());
        let reply = fx
            .run(second.control.resume(ResumeRequest {
                session_id: Some(ORIGIN),
                ..resume(id)
            }))
            .expect("resume");
        assert_eq!(
            reply,
            json!({
                "success": true,
                "status": "resuming",
                "execution_id": id.to_string(),
                "reset_from_step": "retry",
                "steps_reset": 1,
                "message": "Pipeline 'synthetic-alpha' resuming from step 'retry' (1 step(s) \
                            reset). You will be notified when it completes.",
            })
        );
        assert_eq!(finish(&fx, &second, id), ExecutionStatus::Completed);
        assert_eq!(runner.commands(), vec!["tool retry", "tool after"]);
        let registered = second.sessions.registered();
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].external_id, format!("pipeline-{id}"));
        assert_eq!(registered[0].parent_session_id, CALLER);
        let execution = fx
            .run(fx.store().get_execution(id))
            .expect("read resumed run")
            .expect("resumed run");
        assert_eq!(execution.session_id, Some(LIVE_CHILD.id));
        assert_eq!(subscribers(&fx, id), vec![CALLER, ORIGIN]);
    }
}

#[test]
fn a_resume_is_refused_without_a_change() {
    let Some(fx) = Fixture::new() else { return };
    let rig = rig(
        &fx,
        steps(NAME, json!([{"id": "one", "exec": "tool one"}])),
        Runner::new(),
        Arc::default(),
    );
    let error = |request: ResumeRequest| {
        let reply = fx.run(rig.control.resume(request)).expect("reply");
        assert_eq!(reply["success"], false, "{reply}");
        (
            reply["error"].as_str().unwrap().to_owned(),
            reply.get("error_code").cloned(),
        )
    };
    let missing = Uuid::from_u128(9);
    assert_eq!(
        error(resume(missing)),
        (format!("Execution '{missing}' not found"), None)
    );
    let running = fx.seed_execution(NAME, ExecutionStatus::Running);
    assert_eq!(
        error(resume(running)),
        (
            "Only failed pipelines can be resumed (current status: running)".to_owned(),
            None
        )
    );
    // `seed_execution` stores no definition.
    let bare = fx.seed_execution(NAME, ExecutionStatus::Failed);
    fx.seed_step(bare, "one", StepStatus::Failed, None, Some("synthetic"));
    assert_eq!(
        error(resume(bare)),
        (
            format!("Execution '{bare}' has no usable definition snapshot"),
            Some(json!("definition_snapshot_unusable"))
        )
    );
    let gone = fx.seed_execution("synthetic-gone", ExecutionStatus::Failed);
    assert_eq!(error(resume(gone)).0, "Pipeline 'synthetic-gone' not found");
    let snapshot = failed_with_snapshot(&fx);
    let mut named = resume(snapshot);
    named.from_step = Some("two".to_owned());
    assert_eq!(error(named).0, "Step 'two' not found. Available: ['one']");
    assert_eq!(
        error(resume(snapshot)).0,
        "No failed or errored step found to resume from"
    );
    for id in [bare, gone, snapshot] {
        assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Failed);
    }
    assert_eq!(
        step_states(&fx, bare),
        vec![("one".to_owned(), StepStatus::Failed)]
    );
}

/// A failed execution with a usable definition and one completed step.
fn failed_with_snapshot(fx: &Fixture) -> Uuid {
    let definition = steps(NAME, json!([{"id": "one", "exec": "tool one"}]));
    failed_at(fx, &definition, "one", StepStatus::Completed)
}

/// A failed execution of `definition` whose one step row reads `status`.
fn failed_at(fx: &Fixture, definition: &Value, step: &str, status: StepStatus) -> Uuid {
    let row = fx
        .run(fx.store().create_execution(CreateExecution {
            pipeline_name: NAME.to_owned(),
            inputs_json: Some("{}".to_owned()),
            session_id: Some(CALLER),
            definition_json: Some(definition.to_string()),
            project_id: Some(PROJECT),
            ..CreateExecution::default()
        }))
        .expect("seed");
    fx.seed_step(row.id, step, status, Some("{}"), None);
    seed_launch_scope(fx, row.id);
    fx.sql(&format!(
        "UPDATE pipeline_executions SET status = 'failed' WHERE id = '{}'",
        row.id
    ));
    row.id
}

fn seed_launch_scope(fx: &Fixture, id: Uuid) {
    fx.sql(&format!(
        "UPDATE pipeline_executions SET launch_scope = jsonb_build_object(\
         'project_id', '{PROJECT}'::uuid, 'machine_id', '{MACHINE}'::uuid, \
         'session_id', NULL, 'kind', 'no_request') WHERE id = '{id}'"
    ));
}

/// Another project's failed run reads as missing, before anything is claimed.
#[test]
fn a_resume_from_another_project_starts_nothing() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps(NAME, json!([{"id": "one", "exec": "tool one"}]));
    let id = failed_at(&fx, &definition, "one", StepStatus::Failed);
    let runner = Runner::new();
    let rig = rig(&fx, definition, runner.clone(), Arc::default());
    let before = (fx.execution(id), fx.steps(id));
    let mut request = resume(id);
    request.project_id = Uuid::from_u128(9);
    let reply = fx.run(rig.control.resume(request)).expect("reply");
    assert_eq!(
        reply,
        json!({"success": false, "error": format!("Execution '{id}' not found")})
    );
    assert!(!rig.control.is_active(id));
    assert_eq!((fx.execution(id), fx.steps(id)), before);
    assert!(subscribers(&fx, id).is_empty());
    assert!(runner.commands().is_empty());
}

#[test]
fn of_two_resumes_one_wins() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps(NAME, json!([{"id": "one", "exec": "tool one"}]));
    let failing = Runner::with(&[("tool one", exit(1, "", "no"))]);
    let first = rig(&fx, definition.clone(), failing, Arc::default());
    let id = start(&fx, &first);
    finish(&fx, &first, id);
    let runner = Runner::new();
    let rig = rig(&fx, definition, runner.clone(), Arc::default());
    let replies = fx.run(async {
        let one = tokio::spawn({
            let control = rig.control.clone();
            async move { control.resume(resume(id)).await.expect("reply") }
        });
        let two = rig.control.resume(resume(id)).await.expect("reply");
        [one.await.expect("join"), two]
    });
    let won = replies.iter().filter(|r| r["success"] == true).count();
    assert_eq!(won, 1, "{replies:?}");
    finish(&fx, &rig, id);
    assert_eq!(runner.commands(), vec!["tool one"]);
}

#[test]
fn every_tool_call_carries_the_launcher_nested_runs_included() {
    let Some(fx) = Fixture::new() else { return };
    let tools = Arc::new(Tools::default());
    let parent = steps(
        NAME,
        json!([tool_step("own", "plain"), {"id": "nest", "invoke_pipeline": "synthetic-child"}]),
    );
    let child = steps("synthetic-child", json!([tool_step("inner", "plain")]));
    let rig = rig_with(&fx, &[parent, child], Runner::new(), tools.clone(), local());
    let launcher = LauncherScope::bound(Some(USER.to_string()));
    let mut request = launch();
    request.launcher = launcher.clone();
    let id = id_of(&fx.run(rig.control.run(request)).expect("run"));
    assert_eq!(finish(&fx, &rig, id), ExecutionStatus::Completed);
    let seen = tools.launchers.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0].0, seen[1].0, "the nested run is its own execution");
    assert!(seen.iter().all(|(_, scope)| *scope == launcher), "{seen:?}");
}

/// A run held open in a tool call, and the counter of its drop.
fn held(fx: &Fixture, host: Host) -> (Rig, Uuid, Arc<AtomicUsize>) {
    let dropped = Arc::new(AtomicUsize::new(0));
    let (rig, id) = held_by(fx, host, stuck(dropped.clone()));
    (rig, id, dropped)
}

fn held_by(fx: &Fixture, host: Host, act: Act) -> (Rig, Uuid) {
    let tools = acting("hold", act);
    let definition = steps(
        NAME,
        json!([tool_step("hold", "hold"), tool_step("next", "plain")]),
    );
    let rig = rig_with(fx, &[definition], Runner::new(), tools.clone(), host);
    let id = start(fx, &rig);
    until(fx, "the held call", || {
        !tools.called.lock().unwrap().is_empty()
    });
    (rig, id)
}

fn foreground_http(fx: &Fixture) -> (Rig, Uuid, Arc<AtomicUsize>, JoinHandle<StatusCode>) {
    let dropped = Arc::new(AtomicUsize::new(0));
    let tools = acting("hold", stuck(dropped.clone()));
    let definition = steps(NAME, json!([tool_step("hold", "hold")]));
    let rig = rig_with(fx, &[definition], Runner::new(), tools.clone(), local());
    let family = PipelineExecutions::new(fx.pool(), Arc::clone(&rig.control));
    let request = Request::post("/api/pipelines/run")
        .header("content-type", "application/json")
        .extension(Admission::Admitted(Caller::Browser {
            user_id: USER.to_string(),
        }))
        .body(Body::from(
            json!({"name": NAME, "project_id": PROJECT}).to_string(),
        ))
        .unwrap();
    let peer = SocketAddr::from(([127, 0, 0, 1], 41000));
    let request = fx.spawn(async move {
        match family.serve_claim(&(), peer, request).await {
            Err(response) => response.status(),
            Ok(_) => panic!("foreground pipeline route was declined"),
        }
    });
    until(fx, "the foreground call", || {
        request.is_finished() || !tools.called.lock().unwrap().is_empty()
    });
    assert!(
        !request.is_finished(),
        "foreground request ended while its step was pending"
    );
    let id = fx.executions()[0].id;
    assert!(rig.control.is_active(id));
    (rig, id, dropped, request)
}

#[test]
fn foreground_http_run_is_cancellable_through_shared_control() {
    let Some(fx) = Fixture::new() else { return };
    let (rig, id, dropped, reply) = foreground_http(&fx);
    let cancelled = fx
        .run(rig.control.cancel(id, Some(&Owner)))
        .expect("cancel reply");
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(!rig.control.is_active(id));
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Cancelled);
    let status = fx.run(async { tokio::time::timeout(Duration::from_secs(5), reply).await });
    assert_eq!(
        status.expect("request finished").expect("HTTP response"),
        StatusCode::OK
    );
}

#[test]
fn foreground_http_run_is_stopped_with_shared_control() {
    let Some(fx) = Fixture::new() else { return };
    let (rig, id, dropped, reply) = foreground_http(&fx);
    fx.run(rig.control.stop());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(!rig.control.is_active(id));
    let status = fx.run(async { tokio::time::timeout(Duration::from_secs(5), reply).await });
    assert!(status.expect("request finished").is_ok());
}

#[test]
fn dropped_foreground_http_request_preserves_shared_control() {
    let Some(fx) = Fixture::new() else { return };
    let (rig, id, dropped, reply) = foreground_http(&fx);
    reply.abort();
    assert!(
        fx.run(reply)
            .expect_err("aborted HTTP request")
            .is_cancelled()
    );
    assert!(rig.control.is_active(id));
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    fx.run(rig.control.stop());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(!rig.control.is_active(id));
}

/// Agents that appear between the first listing and the run's stop: the caller's own are killed
/// too, one on a machine the caller does not own is left alone. The reply counts
/// that one and names an own agent whose kill failed.
#[test]
fn a_cancel_stops_an_agent_spawned_while_the_run_was_stopping() {
    let Some(fx) = Fixture::new() else { return };
    let host = local();
    let agents = host.agents.clone();
    let spawn = Arc::new(move || {
        agents.lock().unwrap().extend([
            ChildRun {
                id: LATE,
                machine_id: MACHINE,
            },
            ChildRun {
                id: LATE_FOREIGN,
                machine_id: FOREIGN,
            },
            ChildRun {
                id: STUBBORN,
                machine_id: MACHINE,
            },
        ]);
    });
    let (rig, id) = held_by(&fx, host, stuck_until(spawn));
    let reply = fx.run(rig.control.cancel(id, Some(&Owner))).expect("reply");
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(
        *rig.host.killed.lock().unwrap(),
        vec![AGENT, LATE, STUBBORN]
    );
    assert_eq!(reply["agents_not_owned"], 1);
    assert_eq!(reply["agents_not_killed"], json!([STUBBORN.to_string()]));
    assert!(!reply.to_string().contains(&LATE_FOREIGN.to_string()));
}

/// A child session registered after the first listing, on a machine the caller does not own.
#[test]
fn a_late_child_session_of_another_owner_is_left_open() {
    let Some(fx) = Fixture::new() else { return };
    let mut host = local();
    host.child_machine = Some(FOREIGN);
    let sessions: Arc<OnceLock<Arc<Sessions>>> = Arc::default();
    let register = {
        let sessions = sessions.clone();
        Arc::new(move || {
            let sessions = sessions.get().expect("sessions");
            sessions.hidden.store(false, Ordering::SeqCst);
        })
    };
    let (rig, id) = held_by(&fx, host, stuck_until(register));
    // Until its child session is registered, the row still names the caller's.
    rig.sessions.hidden.store(true, Ordering::SeqCst);
    fx.sql(&format!(
        "UPDATE pipeline_executions SET session_id = '{CALLER}' WHERE id = '{id}'"
    ));
    assert!(sessions.set(rig.sessions.clone()).is_ok());
    let reply = fx.run(rig.control.cancel(id, Some(&Owner))).expect("reply");
    assert_eq!(reply["success"], true, "{reply}");
    assert!(rig.sessions.closed().is_empty());
    assert_eq!(reply["session_left_open"], true);
    assert!(!reply.to_string().contains(&LIVE_CHILD.id.to_string()));
    assert_eq!(*rig.host.killed.lock().unwrap(), vec![AGENT]);
}

/// A second cancel that arrives while the first still waits for the run to stop: the run is gone
/// before either settles the row, and the one that settles it also finds the late agent.
#[test]
fn two_cancels_at_once_settle_and_sweep_once() {
    let Some(fx) = Fixture::parallel() else {
        return;
    };
    let host = local();
    let stopping = Arc::new(Notify::new());
    let (release, stopped) = mpsc::channel();
    let stopped = Mutex::new(stopped);
    let slow_stop = {
        let (agents, stopping) = (host.agents.clone(), stopping.clone());
        Arc::new(move || {
            stopping.notify_one();
            stopped
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            agents.lock().unwrap().push(ChildRun {
                id: LATE,
                machine_id: MACHINE,
            });
        })
    };
    let (rig, id) = held_by(&fx, host, stuck_until(slow_stop));
    rig.sessions
        .closed_is_inactive
        .store(true, Ordering::SeqCst);
    let [first, second] = fx.run(async {
        let first = tokio::spawn({
            let control = rig.control.clone();
            async move { control.cancel(id, None).await.expect("reply") }
        });
        tokio::time::timeout(Duration::from_secs(5), stopping.notified())
            .await
            .expect("the first cancel reached the running step");
        let mut second = pin!(rig.control.cancel(id, None));
        let blocked = tokio::time::timeout(Duration::from_secs(2), second.as_mut()).await;
        release.send(()).expect("release the first cancellation");
        assert!(
            blocked.is_err(),
            "the second cancel answered before the first settled"
        );
        [first.await.expect("join"), second.await.expect("reply")]
    });
    assert_eq!(first["success"], true, "{first}");
    assert_eq!(
        second["error"],
        "Pipeline already in a terminal state (current status: cancelled)"
    );
    assert_eq!(*rig.host.killed.lock().unwrap(), vec![AGENT, LATE]);
    assert_eq!(rig.sessions.closed(), vec![LIVE_CHILD.id]);
}

/// A cancel that arrives after a launch wrote its running row and before the run is on the list.
/// The table lock holds the launch between the two, at its subscription. No tool is called after
/// the cancel has answered.
#[test]
fn a_cancel_during_a_launch_is_followed_by_no_step() {
    let Some(fx) = Fixture::new() else { return };
    let dropped = Arc::new(AtomicUsize::new(0));
    let tools = acting("hold", stuck(dropped));
    let definition = steps(NAME, json!([tool_step("hold", "hold")]));
    let rig = rig(&fx, definition, Runner::new(), tools.clone());
    fx.sql("BEGIN; LOCK TABLE completion_subscribers IN EXCLUSIVE MODE");
    let control = rig.control.clone();
    let launched = fx.spawn(async move { control.run(launch()).await });
    let store = fx.store();
    let rows = || {
        fx.run(store.list_executions(None, ExecutionFilter::default(), 10, 0))
            .expect("executions")
    };
    until(&fx, "the row", || !rows().is_empty());
    let id = rows()[0].id;
    assert!(!rig.control.is_active(id), "the launch is held before it");
    let (control, seen) = (rig.control.clone(), tools.clone());
    let mut cancelled = pin!(async move {
        let reply = control.cancel(id, None).await;
        (reply, seen.called.lock().unwrap().len())
    });
    let blocked =
        fx.run(async { tokio::time::timeout(Duration::from_secs(1), cancelled.as_mut()).await });
    assert!(blocked.is_err(), "cancel waits for launch");
    fx.sql("COMMIT");
    let launched = fx.run(launched).expect("join").expect("reply");
    let (cancelled, calls) = fx.run(cancelled);
    let cancelled = cancelled.expect("reply");
    assert_eq!(id_of(&launched), id);
    assert_eq!(cancelled["success"], true, "{cancelled}");
    until(&fx, "the run to end", || !rig.control.is_active(id));
    assert_eq!(tools.called.lock().unwrap().len(), calls);
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Cancelled);
    assert!(
        step_states(&fx, id)
            .iter()
            .all(|(_, status)| *status == StepStatus::Cancelled)
    );
}

/// A cancel that arrives after a resume claimed the row and before its run is on the list. The
/// lock on the step row holds the resume between the two.
#[test]
fn a_cancel_during_a_resume_leaves_nothing_to_run() {
    let Some(fx) = Fixture::new() else { return };
    let dropped = Arc::new(AtomicUsize::new(0));
    let definition = steps(NAME, json!([tool_step("hold", "hold")]));
    let id = failed_at(&fx, &definition, "hold", StepStatus::Failed);
    let rig = rig(
        &fx,
        definition,
        Runner::new(),
        acting("hold", stuck(dropped)),
    );
    fx.sql(&format!(
        "BEGIN; SELECT id FROM step_executions WHERE execution_id = '{id}' FOR UPDATE"
    ));
    let control = rig.control.clone();
    let resumed = fx.spawn(async move { control.resume(resume(id)).await });
    until(&fx, "the claim", || {
        fx.execution(id).unwrap().status == ExecutionStatus::Running
    });
    let control = rig.control.clone();
    let mut cancelled = pin!(async move { control.cancel(id, None).await });
    let blocked =
        fx.run(async { tokio::time::timeout(Duration::from_secs(1), cancelled.as_mut()).await });
    assert!(blocked.is_err(), "cancel waits for resume");
    fx.sql("COMMIT");
    let resumed = fx.run(resumed).expect("join").expect("reply");
    let cancelled = fx.run(cancelled).expect("reply");
    assert_eq!(resumed["success"], true, "{resumed}");
    assert_eq!(cancelled["success"], true, "{cancelled}");
    until(&fx, "the run to end", || !rig.control.is_active(id));
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Cancelled);
    assert_eq!(
        step_states(&fx, id),
        vec![("hold".to_owned(), StepStatus::Cancelled)]
    );
}

/// The other two orders: a cancel before the resume finds a failed run and changes nothing, and
/// a resume after a cancel finds a cancelled one and starts nothing.
#[test]
fn a_cancel_before_a_resume_and_a_resume_after_a_cancel() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps(NAME, json!([{"id": "one", "exec": "tool one"}]));
    let id = failed_at(&fx, &definition, "one", StepStatus::Failed);
    let runner = Runner::new();
    let rig = rig(&fx, definition, runner.clone(), Arc::default());
    let early = fx.run(rig.control.cancel(id, None)).expect("reply");
    assert_eq!(early, already("failed"));
    let resumed = fx.run(rig.control.resume(resume(id))).expect("reply");
    assert_eq!(resumed["success"], true, "{resumed}");
    assert_eq!(finish(&fx, &rig, id), ExecutionStatus::Completed);
    assert_eq!(runner.commands(), vec!["tool one"]);

    let (rig, id, _) = held(&fx, local());
    let cancelled = fx.run(rig.control.cancel(id, None)).expect("reply");
    assert_eq!(cancelled["success"], true, "{cancelled}");
    let before = (fx.execution(id), fx.steps(id));
    let late = fx.run(rig.control.resume(resume(id))).expect("reply");
    assert_eq!(
        late["error"],
        "Only failed pipelines can be resumed (current status: cancelled)"
    );
    assert!(!rig.control.is_active(id));
    assert_eq!((fx.execution(id), fx.steps(id)), before);
}

fn already(status: &str) -> Value {
    json!({
        "success": false,
        "error": format!("Pipeline already in a terminal state (current status: {status})"),
    })
}

/// A run that goes on after its approval is on the list like any other: a second approval of
/// the token starts nothing, and a cancel stops it.
#[test]
fn a_cancel_stops_a_run_that_an_approval_continued() {
    let Some(fx) = Fixture::new() else { return };
    let dropped = Arc::new(AtomicUsize::new(0));
    let tools = acting("hold", stuck(dropped.clone()));
    let mut step = tool_step("hold", "hold");
    step["approval"] = json!({"required": true});
    let definition = steps(NAME, json!([step]));
    let id = fx.seed_run(PROJECT, NAME, Some(&definition), &json!({}));
    seed_launch_scope(&fx, id);
    fx.wait_at(id, "hold", "synthetic-token");
    let rig = rig(&fx, definition, Runner::new(), tools.clone());
    let control = rig.control.clone();
    let approved = fx.spawn(async move {
        control
            .approve("synthetic-token", None, LauncherScope::unbound())
            .await
    });
    until(&fx, "the held call", || {
        !tools.called.lock().unwrap().is_empty()
    });
    assert!(rig.control.is_active(id));
    fx.run(
        rig.control
            .approve("synthetic-token", None, LauncherScope::unbound()),
    )
    .expect_err("a used token");
    let reply = fx.run(rig.control.cancel(id, None)).expect("reply");
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert_eq!(
        step_states(&fx, id),
        vec![("hold".to_owned(), StepStatus::Cancelled)]
    );
    let row = fx.run(approved).expect("join").expect("the run's row");
    assert_eq!(row.status, ExecutionStatus::Cancelled);
}

/// The run is stopped but its row could not be written: the row reads running until a second
/// cancel settles it.
#[test]
fn a_second_cancel_settles_a_row_the_first_could_not_write() {
    let Some(fx) = Fixture::new() else { return };
    let (rig, id, dropped) = held(&fx, local());
    fx.sql(
        "CREATE FUNCTION fixture_refuse() RETURNS trigger LANGUAGE plpgsql AS
           'BEGIN RAISE EXCEPTION ''synthetic refusal''; END';
         CREATE TRIGGER fixture_refuse BEFORE UPDATE ON pipeline_executions
           FOR EACH ROW EXECUTE FUNCTION fixture_refuse();",
    );
    let first = fx.run(rig.control.cancel(id, Some(&Owner))).expect("reply");
    assert_eq!(first["success"], false, "{first}");
    let error = first["error"].as_str().unwrap();
    assert!(
        error.starts_with("Failed to update execution status: "),
        "{error}"
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(!rig.control.is_active(id));
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Running);
    assert!(rig.host.killed.lock().unwrap().is_empty());

    fx.sql("DROP TRIGGER fixture_refuse ON pipeline_executions");
    let second = fx.run(rig.control.cancel(id, Some(&Owner))).expect("reply");
    assert_eq!(second["success"], true, "{second}");
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Cancelled);
    assert_eq!(*rig.host.killed.lock().unwrap(), vec![AGENT]);
    assert_eq!(rig.sessions.closed(), vec![LIVE_CHILD.id]);
}

/// The recorded `owner_cancel` case, on a run that is going.
#[test]
fn an_owner_cancels_a_running_execution() {
    let Some(fx) = Fixture::new() else { return };
    let (rig, id, dropped) = held(&fx, local());
    rig.sessions
        .closed_is_inactive
        .store(true, Ordering::SeqCst);
    let reply = fx.run(rig.control.cancel(id, Some(&Owner))).expect("reply");
    let short = &id.to_string()[..8];
    assert_eq!(
        reply,
        json!({
            "success": true,
            "status": "cancelled",
            "execution_id": id.to_string(),
            "message": format!("Pipeline '{NAME}' execution {short} has been cancelled."),
        })
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(!rig.control.is_active(id));
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Cancelled);
    assert_eq!(
        step_states(&fx, id),
        vec![("hold".to_owned(), StepStatus::Cancelled)]
    );
    assert_eq!(*rig.host.killed.lock().unwrap(), vec![AGENT]);
    assert_eq!(rig.sessions.closed(), vec![LIVE_CHILD.id]);

    let again = fx.run(rig.control.cancel(id, None)).expect("reply");
    assert_eq!(
        again,
        json!({
            "success": false,
            "error": "Pipeline already in a terminal state (current status: cancelled)",
        })
    );
}

/// The recorded `foreign_cancel` case, for each target the caller may not own.
#[test]
fn a_foreign_cancel_changes_nothing() {
    let foreign = ChildRun {
        id: AGENT,
        machine_id: FOREIGN,
    };
    for (machine, agents, code) in [
        (Some(FOREIGN), vec![], "machine_not_owned"),
        (Some(MACHINE), vec![foreign], "machine_not_owned"),
        (None, vec![], "machine_not_found"),
    ] {
        let Some(fx) = Fixture::new() else { return };
        let host = Host {
            machine,
            child_machine: machine,
            agents: Arc::new(Mutex::new(agents)),
            killed: Mutex::default(),
        };
        let (rig, id, dropped) = held(&fx, host);
        let before = (fx.execution(id), fx.steps(id));
        let reply = fx.run(rig.control.cancel(id, Some(&Owner))).expect("reply");
        assert_eq!(
            reply,
            json!({
                "success": false,
                "error": format!("Pipeline cancel refused: {code}"),
                "error_code": code,
            })
        );
        assert_eq!((fx.execution(id), fx.steps(id)), before);
        assert!(rig.control.is_active(id));
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        assert!(rig.host.killed.lock().unwrap().is_empty());
        assert!(rig.sessions.closed().is_empty());
        fx.run(rig.control.stop());
    }
}

/// A step cancels the run it belongs to, from the run itself and from a nested run.
#[test]
fn a_step_that_cancels_its_own_run_finishes_its_call() {
    for nested in [false, true] {
        let Some(fx) = Fixture::new() else { return };
        let slot: Arc<OnceLock<(Arc<RunControl>, Uuid)>> = Arc::default();
        let answered = Arc::new(AtomicUsize::new(0));
        let act: Act = {
            let (slot, answered) = (slot.clone(), answered.clone());
            Arc::new(move |_| {
                let (slot, answered) = (slot.clone(), answered.clone());
                Box::pin(async move {
                    while slot.get().is_none() {
                        tokio::task::yield_now().await;
                    }
                    let (control, id) = slot.get().expect("control");
                    let reply = control.cancel(*id, None).await.expect("cancel");
                    assert_eq!(reply["success"], true, "{reply}");
                    answered.fetch_add(1, Ordering::SeqCst);
                    reply
                })
            })
        };
        let tools = acting("cancel", act);
        let own = json!([tool_step("self", "cancel"), tool_step("next", "plain")]);
        let definitions = if nested {
            vec![
                steps(
                    NAME,
                    json!([{"id": "self", "invoke_pipeline": "synthetic-child"},
                           tool_step("next", "plain")]),
                ),
                steps("synthetic-child", json!([tool_step("inner", "cancel")])),
            ]
        } else {
            vec![steps(NAME, own)]
        };
        let rig = rig_with(&fx, &definitions, Runner::new(), tools.clone(), local());
        let id = start(&fx, &rig);
        assert!(slot.set((rig.control.clone(), id)).is_ok());
        assert_eq!(finish(&fx, &rig, id), ExecutionStatus::Cancelled);
        assert_eq!(answered.load(Ordering::SeqCst), 1, "nested: {nested}");
        assert_eq!(
            step_states(&fx, id),
            vec![("self".to_owned(), StepStatus::Cancelled)]
        );
        assert_eq!(*tools.called.lock().unwrap(), vec!["cancel"]);
    }
}

/// A run nobody drives here (after a restart, or waiting for approval) still cancels.
#[test]
fn a_run_without_a_task_is_cancelled_on_its_row() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps(NAME, json!([tool_step("only", "echo")]));
    let rig = rig(&fx, definition, Runner::new(), Arc::default());
    let id = fx.seed_execution(NAME, ExecutionStatus::Running);
    fx.seed_step(id, "done", StepStatus::Completed, Some("{}"), None);
    fx.seed_step(id, "current", StepStatus::Running, None, None);
    let reply = fx.run(rig.control.cancel(id, None)).expect("reply");
    assert_eq!(reply["success"], true);
    assert_eq!(
        step_states(&fx, id),
        vec![
            ("done".to_owned(), StepStatus::Completed),
            ("current".to_owned(), StepStatus::Cancelled),
        ]
    );
}

#[test]
fn a_guard_step_fails_its_run() {
    assert_eq!(
        fail("synthetic guard reply"),
        json!({"success": false, "error": "synthetic guard reply"})
    );
    let Some(fx) = Fixture::new() else { return };
    let tools = acting("guard", Arc::new(|_| Box::pin(async { fail("stop here") })));
    let definition = steps(NAME, json!([tool_step("guard", "guard")]));
    let rig = rig(&fx, definition, Runner::new(), tools);
    let id = start(&fx, &rig);
    assert_eq!(finish(&fx, &rig, id), ExecutionStatus::Failed);
    let error = fx.steps(id)[0].error.clone().unwrap_or_default();
    assert!(error.ends_with("returned error: stop here"), "{error}");
}

fn notices(rig: &Rig) -> Vec<String> {
    let entries = rig.log.entries();
    entries
        .into_iter()
        .filter(|entry| entry.starts_with("notify:"))
        .collect()
}

#[test]
fn a_completion_before_the_reread_is_delivered_once() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps(NAME, json!([tool_step("only", "echo")]));
    let rig = rig(&fx, definition, Runner::new(), Arc::default());
    // Ended before the subscription: the reread delivers what the run could not.
    let ended = fx.seed_execution(NAME, ExecutionStatus::Running);
    fx.run(
        fx.store()
            .fail_execution(ended, Some(r#"{"error": "stored"}"#), "synthetic failure"),
    )
    .expect("fail");
    fx.run(rig.control.subscribe(ended, CALLER))
        .expect("subscribe");
    assert_eq!(notices(&rig), vec!["notify:failed:synthetic failure"]);

    // Still going: nothing is delivered, and the subscription stays for the run's own end.
    let going = fx.seed_execution(NAME, ExecutionStatus::Running);
    fx.run(rig.control.subscribe(going, CALLER))
        .expect("subscribe");
    assert_eq!(notices(&rig).len(), 1);
    assert_eq!(subscribers(&fx, going), vec![CALLER, ORIGIN]);

    // Completed and served between the subscribe and the reread: the subscription is gone.
    let served = fx.seed_execution(NAME, ExecutionStatus::Completed);
    fx.sql(
        "CREATE FUNCTION fixture_serve() RETURNS trigger LANGUAGE plpgsql AS
           'BEGIN DELETE FROM completion_subscribers WHERE completion_id = NEW.completion_id;
             RETURN NULL; END';
         CREATE TRIGGER fixture_serve AFTER INSERT ON completion_subscribers
           FOR EACH ROW EXECUTE FUNCTION fixture_serve();",
    );
    fx.run(rig.control.subscribe(served, CALLER))
        .expect("subscribe");
    assert_eq!(notices(&rig).len(), 1);
}

const TOKEN: &str = "synthetic-run-control";

fn epoch(fx: &Fixture, epoch: i64) {
    fx.sql(&format!(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{TOKEN}', {epoch}, 'fixture')
         ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch = {epoch}"
    ));
}

/// A run whose lease is superseded, or lost and regained, makes no further tool call and writes
/// nothing more.
#[test]
fn a_run_from_an_earlier_lease_stops_at_its_next_write() {
    for regained in [false, true] {
        let Some(fx) = Fixture::new() else { return };
        epoch(&fx, 1);
        fx.pool().rebind_fence(WriteFence::new(TOKEN, 1));
        let go = Arc::new(AtomicUsize::new(0));
        let act: Act = {
            let go = go.clone();
            Arc::new(move |_| {
                let go = go.clone();
                Box::pin(async move {
                    while go.load(Ordering::SeqCst) == 0 {
                        tokio::task::yield_now().await;
                    }
                    json!({"success": true})
                })
            })
        };
        let tools = acting("hold", act);
        let definition = steps(
            NAME,
            json!([tool_step("hold", "hold"), tool_step("next", "plain")]),
        );
        let rig = rig(&fx, definition, Runner::new(), tools.clone());
        let id = start(&fx, &rig);
        until(&fx, "the held call", || {
            !tools.called.lock().unwrap().is_empty()
        });
        let before = (fx.execution(id), fx.steps(id));
        epoch(&fx, 3);
        if regained {
            fx.pool().rebind_fence(WriteFence::new(TOKEN, 3));
        }
        go.store(1, Ordering::SeqCst);
        until(&fx, "the run to end", || !rig.control.is_active(id));
        assert_eq!((fx.execution(id), fx.steps(id)), before, "{regained}");
        assert_eq!(*tools.called.lock().unwrap(), vec!["hold"], "{regained}");
        // Its row still reads running, so it tells nobody that it failed.
        assert_eq!(rig.log.entries(), Vec::<String>::new(), "{regained}");
        assert!(rig.sessions.closed().is_empty(), "{regained}");
    }
}

/// Approval continues under the scope that launched the run.
#[test]
fn an_approved_run_keeps_the_original_scope() {
    let Some(fx) = Fixture::new() else { return };
    let mut step = tool_step("gated", "plain");
    step["approval"] = json!({"required": true});
    let definition = steps(NAME, json!([step]));
    let tools = Arc::new(Tools::default());
    let rig = rig(&fx, definition, Runner::new(), tools.clone());
    let original = LauncherScope::bound(Some(USER.to_string()));
    let paused = fx
        .run(rig.control.run_foreground(RunRequest {
            launcher: original.clone(),
            ..launch()
        }))
        .expect("launch");
    let Err(gobby_pipelines::executor::ExecError::ApprovalRequired(approval)) = paused else {
        panic!("expected approval, got {paused:?}");
    };
    fx.run(
        rig.control
            .approve(&approval.token, None, LauncherScope::unbound()),
    )
    .expect("approve");
    assert_eq!(
        *tools.launchers.lock().unwrap(),
        vec![(approval.execution_id, original)]
    );
}

#[test]
fn a_revoked_lease_starts_resumes_and_cancels_nothing() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let definition = steps(NAME, json!([{"id": "one", "exec": "tool one"}]));
    let rig = rig(&fx, definition, runner.clone(), Arc::default());
    let failed = failed_with_snapshot(&fx);
    let running = fx.seed_execution(NAME, ExecutionStatus::Running);
    let before = fx.executions();
    fx.pool().revoke_fence();
    let reply = fx.run(rig.control.run(launch())).expect("reply");
    assert_eq!(reply["success"], false);
    let mut from = resume(failed);
    from.from_step = Some("one".to_owned());
    assert!(fx.run(rig.control.resume(from)).is_err());
    let cancel = fx.run(rig.control.cancel(running, None)).expect("reply");
    assert_eq!(cancel["success"], false, "{cancel}");
    assert_eq!(fx.executions(), before);
    assert!(rig.host.killed.lock().unwrap().is_empty());
    assert!(runner.commands().is_empty());
}

#[test]
fn stop_drops_every_run_and_leaves_its_row_for_recovery() {
    let Some(fx) = Fixture::new() else { return };
    let (rig, id, dropped) = held(&fx, local());
    fx.run(rig.control.stop());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(!rig.control.is_active(id));
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Running);
    assert_eq!(
        step_states(&fx, id),
        vec![("hold".to_owned(), StepStatus::Running)]
    );
}

fn audit(fx: &Fixture, id: Uuid) -> Value {
    fx.steps(id)[0].input_json.clone().unwrap()["_memory_writes"].clone()
}

#[test]
fn a_memory_write_is_named_before_the_call_and_settled_after_it() {
    for (tool, target, reply, memory) in [
        (
            "create",
            None,
            json!({"success": true, "memory": {"id": MEMORY}}),
            json!(MEMORY),
        ),
        (
            "update",
            Some(MEMORY),
            json!({"success": true, "memory": {"id": MEMORY}}),
            json!(MEMORY),
        ),
        (
            "delete",
            Some(MEMORY),
            json!({"success": true}),
            json!(MEMORY),
        ),
    ] {
        let Some(fx) = Fixture::new() else { return };
        let during: Arc<Mutex<Option<Value>>> = Arc::default();
        let act: Act = {
            let (during, store) = (during.clone(), Arc::new(fx.store()));
            Arc::new(move |call| {
                let (during, store, reply) = (during.clone(), store.clone(), reply.clone());
                Box::pin(async move {
                    let steps = store.get_steps_for_execution(call.execution_id).await;
                    *during.lock().unwrap() = steps.unwrap()[0].input_json.clone();
                    reply
                })
            })
        };
        let definition = steps(NAME, json!([tool_step("write", tool)]));
        let rig = rig(&fx, definition, Runner::new(), acting(tool, act));
        let id = start(&fx, &rig);
        assert_eq!(finish(&fx, &rig, id), ExecutionStatus::Completed);
        let entry = |outcome: &str, memory: Value| {
            json!([{"server": "synthetic", "tool": tool, "target": target,
                    "outcome": outcome, "memory_id": memory}])
        };
        let during = during
            .lock()
            .unwrap()
            .clone()
            .expect("read during the call");
        assert_eq!(during["_memory_writes"], entry("unknown", Value::Null));
        assert_eq!(audit(&fx, id), entry("written", memory), "{tool}");
        assert!(during.get("inputs").is_some(), "the step context stays");
    }
}

#[test]
fn an_interrupted_memory_write_stays_unknown_through_a_resume() {
    let Some(fx) = Fixture::new() else { return };
    let definition = steps(NAME, json!([tool_step("write", "delete")]));
    let tools = acting("delete", stuck(Arc::default()));
    let first = rig(&fx, definition.clone(), Runner::new(), tools.clone());
    let id = start(&fx, &first);
    until(&fx, "the write", || {
        !tools.called.lock().unwrap().is_empty()
    });
    fx.run(first.control.stop());
    let unknown = json!({"server": "synthetic", "tool": "delete", "target": MEMORY,
                         "outcome": "unknown", "memory_id": null});
    assert_eq!(audit(&fx, id), json!([unknown]));
    fx.run(fx.store().fail_stale_running_executions(&[], 0))
        .expect("restart");
    assert_eq!(audit(&fx, id), json!([unknown]));

    let second = rig(&fx, definition, Runner::new(), Arc::default());
    fx.run(second.control.resume(resume(id))).expect("resume");
    assert_eq!(finish(&fx, &second, id), ExecutionStatus::Completed);
    let writes = audit(&fx, id);
    assert_eq!(writes[0], unknown);
    assert_eq!(writes[1]["outcome"], "written");
    assert_eq!(writes.as_array().unwrap().len(), 2);
}

#[test]
fn a_failed_memory_write_says_so_and_an_unresolved_one_is_not_made() {
    let Some(fx) = Fixture::new() else { return };
    let refusal: Act = Arc::new(|_| Box::pin(async { json!({"success": false, "error": "no"}) }));
    let definition = steps(NAME, json!([tool_step("write", "update")]));
    let rig_ = rig(&fx, definition, Runner::new(), acting("update", refusal));
    let id = start(&fx, &rig_);
    assert_eq!(finish(&fx, &rig_, id), ExecutionStatus::Failed);
    assert_eq!(audit(&fx, id)[0]["outcome"], "failed");

    let tools = Arc::new(Tools::default());
    let definition = steps(NAME, json!([tool_step("write", "unresolved")]));
    let rig = rig(&fx, definition, Runner::new(), tools.clone());
    let id = start(&fx, &rig);
    assert_eq!(finish(&fx, &rig, id), ExecutionStatus::Failed);
    assert!(tools.called.lock().unwrap().is_empty());
    assert_eq!(audit(&fx, id), Value::Null);
}
struct ChangingOwner {
    lost: Arc<std::sync::atomic::AtomicBool>,
    refusal: &'static str,
}

impl MachineOwner for ChangingOwner {
    fn require_owned(&self, machine: Uuid) -> BoxFuture<'_, Result<(), &'static str>> {
        Box::pin(async move {
            if self.lost.load(Ordering::SeqCst) {
                Err(self.refusal)
            } else {
                Owner.require_owned(machine).await
            }
        })
    }
}

#[test]
fn cancel_reports_unknown_child_ownership_and_keeps_cleanup_retryable() {
    let Some(fx) = Fixture::new() else { return };
    let owner = ChangingOwner {
        lost: Arc::default(),
        refusal: "machine_not_found",
    };
    let lose = owner.lost.clone();
    let (rig, id) = held_by(
        &fx,
        local(),
        stuck_until(Arc::new(move || {
            lose.store(true, Ordering::SeqCst);
        })),
    );

    let reply = fx
        .run(rig.control.cancel(id, Some(&owner)))
        .expect("cancel reply");
    assert_eq!(reply["status"], "cancelled", "{reply}");
    assert_eq!(reply["agents_ownership_unknown"], 1, "{reply}");
    assert_eq!(reply["session_left_open"], true, "{reply}");
    assert!(!reply.to_string().contains(&AGENT.to_string()));
    assert!(rig.host.killed.lock().unwrap().is_empty());
    assert!(rig.sessions.closed().is_empty());
}

#[test]
fn cancel_rechecks_the_pipeline_session_owner_before_close() {
    let Some(fx) = Fixture::new() else { return };
    let owner = ChangingOwner {
        lost: Arc::default(),
        refusal: "machine_not_owned",
    };
    let host = local();
    host.agents.lock().unwrap().clear();
    let lose = owner.lost.clone();
    let (rig, id) = held_by(
        &fx,
        host,
        stuck_until(Arc::new(move || {
            lose.store(true, Ordering::SeqCst);
        })),
    );

    let reply = fx
        .run(rig.control.cancel(id, Some(&owner)))
        .expect("cancel reply");
    assert_eq!(reply["status"], "cancelled", "{reply}");
    assert_eq!(reply["session_left_open"], true, "{reply}");
    assert!(rig.sessions.closed().is_empty());
}
