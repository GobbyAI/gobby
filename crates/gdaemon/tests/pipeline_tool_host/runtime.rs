//! One executor runs the synthetic pipeline through the landed host adapters.

use std::sync::{Arc, Mutex};

use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::messaging::Mailbox;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::mcp::compat_client::CompatClient;
use gobby_daemon::pipeline_host::{PipelineRuntime, PipelineToolHost, RuntimePorts};
use gobby_pipelines::executions::{ExecutionStatus, PipelineExecution};
use gobby_pipelines::executor::{
    BoxFuture, CommandRunner, ExecError, ExecOutcome, ExecRequest, PipelineLoader,
    PipelineSessions, PromptFailure, PromptRunner, RegisterSession, SessionRecord,
};
use gobby_pipelines::runs::{ChildRun, ResumeRequest, RunControl, RunHost, RunRequest};
use gobby_pipelines::{model, render::StepRenderer};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{FIRST, Fixture, Gateway, LauncherScope, PROJECT, SERVER, Shared, ToolCaller};
use crate::pipeline_completions::{Dispatcher, Wake};
use crate::pipeline_wait_host::{MACHINE, OTHER_PROJECT, USER};

#[path = "runtime/events.rs"]
mod events;

#[path = "runtime/memory_audit.rs"]
mod memory_audit;
#[path = "runtime/operator.rs"]
mod operator;
#[path = "runtime/recovery.rs"]
mod recovery;

struct Command;

impl CommandRunner for Command {
    fn run(&self, _: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        Box::pin(async {
            ExecOutcome::Exited {
                code: 0,
                stdout: b"fixture-command".to_vec(),
                stderr: Vec::new(),
            }
        })
    }
}

struct Prompt;

impl PromptRunner for Prompt {
    fn call_feature<'a>(
        &'a self,
        _: &'a Value,
        prompt: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<String, PromptFailure>> {
        Box::pin(async move { Ok(format!("response to {prompt}")) })
    }
}

struct Loader(Mutex<Vec<Value>>);

impl Loader {
    fn new(definitions: Vec<Value>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(definitions)))
    }
}

impl PipelineLoader for Loader {
    fn load_pipeline<'a>(
        &'a self,
        name: &'a str,
        project: Uuid,
    ) -> BoxFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            assert!([PROJECT, OTHER_PROJECT].contains(&project));
            Ok(self
                .0
                .lock()
                .expect("fixture definitions")
                .iter()
                .find(|entry| entry["name"].as_str() == Some(name))
                .cloned())
        })
    }
}

struct Sessions;

impl PipelineSessions for Sessions {
    fn find_by_external_id<'a>(
        &'a self,
        _: &'a str,
        _: Uuid,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn find_active_by_external_id<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn register(&self, request: RegisterSession) -> BoxFuture<'_, Result<SessionRecord, String>> {
        Box::pin(async move {
            Ok(SessionRecord {
                id: FIRST,
                parent_session_id: Some(request.parent_session_id),
            })
        })
    }

    fn mark_pipeline_agent_type(&self, _: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

impl RunHost for Sessions {
    fn lineage(&self, session: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>> {
        Box::pin(async move { Ok(vec![session]) })
    }

    fn session_machine(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn child_runs(&self, _: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn kill(&self, _: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { panic!("the fixture launched no agents") })
    }
}

struct Harness {
    control: Arc<RunControl>,
    shared: Arc<Shared>,
    waiter: Arc<CompletionWaiter>,
}

fn compose(fx: &Fixture, loader: Arc<Loader>, compat: Option<Arc<CompatClient>>) -> Harness {
    let (entry, shared) = Gateway::entry();
    compose_with_entry(fx, loader, compat, entry, shared)
}

fn compose_with_entry(
    fx: &Fixture,
    loader: Arc<Loader>,
    compat: Option<Arc<CompatClient>>,
    entry: Arc<super::CallEntry>,
    shared: Arc<Shared>,
) -> Harness {
    let tools = PipelineToolHost::native(entry, Arc::clone(&fx.pool), MACHINE);
    let tools = match compat {
        Some(compat) => tools.with_compat(compat),
        None => tools,
    };
    let prompt: Arc<dyn PromptRunner> = Arc::new(Prompt);
    let sessions = Arc::new(Sessions);
    let mailbox = Arc::new(Mailbox::new(
        Arc::clone(&fx.pool),
        Dispatcher::new(Wake::Delivered),
    ));
    let shared_waiter = Arc::new(CompletionWaiter::default());
    let PipelineRuntime { control, waiter } = PipelineRuntime::new(
        Arc::clone(&fx.pool),
        Arc::clone(&shared_waiter),
        RuntimePorts {
            machine_id: MACHINE,
            system_session_id: FIRST,
            mailbox,
            renderer: StepRenderer::new(Some(Arc::new(Templates::new()))).with_env(Vec::new()),
            commands: Arc::new(Command),
            loader,
            sessions: sessions.clone(),
            runs: sessions,
            tools: Arc::new(tools),
            project: None,
            prompts: Some(Arc::new(move || Some(Arc::clone(&prompt)))),
            settings: None,
            events: None,
            webhooks: None,
        },
    );
    assert!(Arc::ptr_eq(&waiter, &shared_waiter));
    assert!(shared.control.set(Arc::downgrade(&control)).is_ok());
    Harness {
        control,
        shared,
        waiter,
    }
}

fn call(name: &str) -> RunRequest {
    RunRequest {
        name: name.to_owned(),
        inputs: Map::new(),
        project_id: PROJECT,
        session_id: Some(FIRST),
        continuation_prompt: None,
        launcher: LauncherScope::bound(Some(USER.to_string())),
    }
}

#[test]
fn the_composed_hosts_run_and_continue_one_synthetic_pipeline() {
    let Some(fx) = Fixture::new() else { return };
    let settled = fx.execution("completed", Some(json!({"read": "durable"})), None);
    let child = model::normalize(json!({
        "name": "fixture-child",
        "steps": [{"id": "inside", "mcp": {"server": SERVER, "tool": "echo"}}],
        "outputs": {"answer": "${{ steps.inside.output.answer }}"},
    }))
    .expect("valid child definition");
    let definition = model::normalize(json!({
        "name": "fixture-composed",
        "steps": [
            {"id": "shell", "exec": "synthetic-command"},
            {"id": "ask", "prompt": "${{ steps.shell.output.stdout }}"},
            {"id": "call", "mcp": {"server": SERVER, "tool": "echo",
                "arguments": {"k": "${{ steps.ask.output.response }}"}}},
            {"id": "join", "wait": {"completion_id": settled}},
            {"id": "nested", "invoke_pipeline": "fixture-child",
                "approval": {"required": true}},
        ],
        "outputs": {
            "tool": "${{ steps.call.output.answer }}",
            "waited": "${{ steps.join.output.outputs.read }}",
            "nested": "${{ steps.nested.output.output.answer }}",
        },
    }))
    .expect("valid parent definition");
    let cancel = model::normalize(json!({
        "name": "fixture-self-cancel",
        "steps": [
            {"id": "cancel", "mcp": {"server": SERVER, "tool": "cancel_own_run"}},
            {"id": "unexpected", "mcp": {"server": SERVER, "tool": "echo"}},
        ],
    }))
    .expect("valid cancellation definition");
    let Harness {
        control,
        shared,
        waiter,
        ..
    } = compose(&fx, Loader::new(vec![definition, child, cancel]), None);
    let paused = fx
        .run(control.run_foreground(call("fixture-composed")))
        .expect("started");
    let Err(ExecError::ApprovalRequired(approval)) = paused else {
        panic!("the four ungated steps must finish before approval, got {paused:?}");
    };
    assert_eq!(approval.step_id, "nested");
    let id = approval.execution_id;

    let finished = fx
        .run(control.approve(
            &approval.token,
            Some("fixture-reviewer"),
            LauncherScope::unbound(),
        ))
        .expect("approved runtime resumes");
    assert_eq!(finished.id, id);
    assert_eq!(finished.status, ExecutionStatus::Completed);
    assert_eq!(
        finished.outputs_json,
        Some(json!({
            "tool": "fixture-answer",
            "waited": "durable",
            "nested": "fixture-answer",
        }))
    );
    assert_eq!(waiter.notify(settled, &Value::Null), 0);
    let seen = shared.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].arguments["k"], "response to fixture-command");
    let run_ids: Vec<_> = seen
        .iter()
        .map(|call| match &call.caller {
            Some(ToolCaller::DaemonOwned {
                launcher:
                    LauncherScope::Bound {
                        run_fact: Some(run),
                        ..
                    },
            }) => run.run_id().parse::<Uuid>().expect("UUID execution fact"),
            _ => panic!("expected a verified daemon-owned call"),
        })
        .collect();
    assert_eq!(run_ids[0], id);
    assert_ne!(run_ids[1], id);

    let cancelled = fx
        .run(control.run_foreground(call("fixture-self-cancel")))
        .expect("started")
        .expect("inline cancellation returned the settled row");
    assert_eq!(cancelled.status, ExecutionStatus::Cancelled);
    assert_eq!(shared.cancels_answered.load(super::Ordering::SeqCst), 1);
    assert_eq!(shared.seen().len(), 2, "no dispatch after cancellation");
}

const LEASE: &str = "synthetic-composed-pipeline";

#[derive(Debug)]
enum Loss {
    Superseded,
    Revoked,
    Regained,
}

fn epoch(fx: &Fixture, value: i64) {
    fx.sql(&format!(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{LEASE}', {value}, 'fixture')
         ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch = {value}"
    ));
}

fn held_rows(fx: &Fixture) -> (Uuid, Value, Value) {
    let rows = fx.query(
        "SELECT run.id, to_jsonb(run), to_jsonb(step)
         FROM pipeline_executions run
         JOIN step_executions step ON step.execution_id = run.id
         WHERE run.pipeline_name = 'fixture-held' ORDER BY step.id",
        &[],
    );
    assert_eq!(rows.len(), 1, "the held step is the only step");
    (rows[0].get(0), rows[0].get(1), rows[0].get(2))
}

#[test]
fn active_calls_cannot_write_after_lease_supersession() {
    let Some(fx) = Fixture::new() else { return };
    assert!(active_call_after_loss(&fx, Loss::Superseded).is_err());
}

#[test]
fn active_calls_cannot_write_after_lease_revocation() {
    let Some(fx) = Fixture::new() else { return };
    assert!(active_call_after_loss(&fx, Loss::Revoked).is_err());
}

#[test]
fn active_calls_cannot_write_after_lease_reacquisition() {
    let Some(fx) = Fixture::new() else { return };
    assert!(active_call_after_loss(&fx, Loss::Regained).is_err());
}

fn active_call_after_loss(fx: &Fixture, loss: Loss) -> Result<PipelineExecution, ExecError> {
    epoch(fx, 1);
    fx.pool.rebind_fence(WriteFence::new(LEASE, 1));
    let definition = model::normalize(json!({
        "name": "fixture-held",
        "steps": [
            {"id": "hold", "mcp": {"server": SERVER, "tool": "hold"}},
            {"id": "unexpected", "mcp": {"server": SERVER, "tool": "echo"}},
        ],
    }))
    .expect("valid blocking definition");
    let Harness {
        control,
        shared,
        waiter,
        ..
    } = compose(fx, Loader::new(vec![definition]), None);
    let run = Arc::clone(&control);
    let pending = fx.spawn(async move { run.run_foreground(call("fixture-held")).await });
    fx.run(shared.hold_started.notified());
    let before = held_rows(fx);
    assert!(control.is_active(before.0), "{loss:?}");
    match loss {
        Loss::Superseded => epoch(fx, 2),
        Loss::Revoked => fx.pool.revoke_fence(),
        Loss::Regained => {
            fx.pool.revoke_fence();
            epoch(fx, 2);
            fx.pool.rebind_fence(WriteFence::new(LEASE, 2));
        }
    }
    shared.release_hold.notify_one();
    let outcome = fx
        .run(pending)
        .expect("the call task returned")
        .expect("started");
    assert_eq!(held_rows(fx), before, "{loss:?}");
    assert!(shared.seen().is_empty(), "{loss:?}");
    assert_eq!(waiter.notify(before.0, &Value::Null), 0, "{loss:?}");
    outcome
}

fn run_count(fx: &Fixture) -> i64 {
    fx.query("SELECT count(*) FROM pipeline_executions", &[])[0].get(0)
}

#[test]
fn construction_is_inert_and_an_old_controller_cannot_start_under_a_new_lease() {
    let Some(fx) = Fixture::new() else { return };
    epoch(&fx, 1);
    fx.pool.rebind_fence(WriteFence::new(LEASE, 1));
    let definition = model::normalize(json!({
        "name": "fixture-lease",
        "steps": [{"id": "finish", "exec": "synthetic-command"}],
    }))
    .expect("valid lease definition");
    let loader = Loader::new(vec![definition]);
    let before = run_count(&fx);
    let first = compose(&fx, Arc::clone(&loader), None);
    assert_eq!(run_count(&fx), before, "composition starts no run");
    assert!(first.shared.seen().is_empty());
    assert!(
        fx.run(first.control.run_foreground(call("fixture-lease")))
            .expect("active lease starts")
            .is_ok()
    );
    let before_loss = run_count(&fx);
    fx.pool.revoke_fence();
    epoch(&fx, 2);
    fx.pool.rebind_fence(WriteFence::new(LEASE, 2));
    assert!(
        fx.run(first.control.run_foreground(call("fixture-lease")))
            .is_err(),
        "a runtime from the lost lease cannot start work under its successor"
    );
    assert_eq!(run_count(&fx), before_loss);
    let next = compose(&fx, loader, None);
    assert!(
        fx.run(next.control.run_foreground(call("fixture-lease")))
            .expect("the new lease starts")
            .is_ok()
    );
    assert_eq!(run_count(&fx), before_loss + 1);
}

#[test]
fn one_controller_routes_start_resume_approve_and_cancel_in_both_projects() {
    let Some(fx) = Fixture::new() else { return };
    let definition = model::normalize(json!({
        "name": "fixture-shared-control",
        "steps": [
            {"id": "gate", "exec": "synthetic-command", "approval": {"required": true}},
            {"id": "hold", "mcp": {"server": SERVER, "tool": "hold"}},
        ],
    }))
    .expect("valid control definition");
    let Harness {
        control, shared, ..
    } = compose(&fx, Loader::new(vec![definition]), None);
    for project in [PROJECT, OTHER_PROJECT] {
        let request = RunRequest {
            project_id: project,
            session_id: None,
            ..call("fixture-shared-control")
        };
        let paused = fx.run(control.run_foreground(request)).expect("started");
        let Err(ExecError::ApprovalRequired(approval)) = paused else {
            panic!("project {project} must reach the approval gate, got {paused:?}");
        };
        let id = approval.execution_id;
        let run = Arc::clone(&control);
        let pending = fx.spawn(async move {
            run.approve(&approval.token, None, LauncherScope::unbound())
                .await
        });
        fx.run(shared.hold_started.notified());
        assert!(control.is_active(id), "project {project}");
        let resume = fx
            .run(control.resume(ResumeRequest {
                execution_id: id,
                project_id: project,
                session_id: None,
                from_step: None,
                launcher: LauncherScope::unbound(),
            }))
            .expect("resume request answered");
        assert_eq!(resume["success"], false, "already active in {project}");
        let cancelled = fx
            .run(control.cancel(id, None))
            .expect("cancel request answered");
        assert_eq!(cancelled["success"], true, "project {project}");
        let row = fx
            .run(pending)
            .expect("approval call returned")
            .expect("settled row");
        assert_eq!(row.project_id, project);
        assert_eq!(row.status, ExecutionStatus::Cancelled);
        assert!(!control.is_active(id), "project {project}");
    }
}
