//! The tools that start, resume and cancel expansion runs, called by name through their
//! candidate registry. Ruling 50: a caller of another project is served, as in Python.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gobby_agents::completion_wait::CompletionWaiter;
use gobby_core::family::{ConfigEpoch, Extensions, config_channel};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::expansion_runtime::tools::candidate_fragments;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::cancel::{CallEntry, Registry};
use gobby_daemon::mcp::dispatch::PreDispatch;
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::pipeline_host::{CompletionReads, PipelineToolHost};
use gobby_pipelines::executions::ExecutionStatus;
use gobby_pipelines::executor::{
    ApprovalManager, BoxFuture, CommandRunner, ExecOutcome, ExecRequest, ExecuteRequest, Executor,
    ToolCall, ToolCallFailure, ToolHost, ToolReply,
};
use gobby_pipelines::{model, render::StepRenderer};
use gobby_plans::expansion_runs::{self, ExpansionStatus};
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::mcp::{OPS_SERVER, compose, expansion_candidate_fragments};
use gobby_templates::decode_definition_yaml;
use gobby_workflows::templates::Templates;
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::super::{row, run};
use super::{
    FIRST, Fixture, MACHINE, OTHER_PROJECT, PLAN_PATH, PROJECT, ROOT, SECOND, USER, fixture, pool,
    runtime, seed_checkout,
};
use crate::pipeline_tool_host::{
    CountingPolicy, Launchers, NoSessions, NoUpstream, api_key_launcher, call as step_call, running,
};

const START: &str = "start_expansion_run";
const RESUME: &str = "resume_expansion_run";
const CANCEL: &str = "cancel_expansion_run";
const NO_SESSION: &str = "No session context available. Ensure session_id is set.";
const LIMIT: Duration = Duration::from_secs(10);

/// Lets every close pass.
pub(super) struct Allowing;

impl ClosureEvaluator for Allowing {
    fn evaluate<'a>(
        &'a self,
        _snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        Box::pin(async { Ok(allowed()) })
    }
}

fn allowed() -> ClosureDecision {
    ClosureDecision {
        allowed: true,
        blockers: Vec::new(),
        policy_revision: "policy".into(),
        snapshot_revision: "snapshot".into(),
    }
}

/// Lets a close pass once it is released.
#[derive(Default)]
struct Held {
    entered: Notify,
    release: Notify,
}

impl ClosureEvaluator for Held {
    fn evaluate<'a>(
        &'a self,
        _snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        Box::pin(async {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(allowed())
        })
    }
}

fn registry(
    pool: &Arc<Pool>,
    waiter: &Arc<CompletionWaiter>,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Result<ToolRegistry> {
    let (runtime, _) = runtime(pool, waiter);
    Ok(ToolRegistry::new(compose(candidate_fragments(
        Arc::clone(pool),
        runtime,
        evaluator,
        MACHINE,
    )))?)
}

struct Tools {
    registry: ToolRegistry,
    waiter: Arc<CompletionWaiter>,
    pool: Arc<Pool>,
}

impl Tools {
    fn new(fixture: &Fixture) -> Result<Self> {
        Self::closing_by(fixture, Arc::new(Allowing))
    }

    fn closing_by(fixture: &Fixture, evaluator: Arc<dyn ClosureEvaluator>) -> Result<Self> {
        let pool = pool(fixture);
        let waiter = Arc::new(CompletionWaiter::default());
        Ok(Self {
            registry: registry(&pool, &waiter, evaluator)?,
            waiter,
            pool,
        })
    }

    fn require(&self, tool: &str) {
        assert!(
            self.registry.tool(OPS_SERVER, tool).is_some(),
            "{tool} is missing from the candidate"
        );
    }

    /// The tool's own answer. The gateway owns a reply's `success`, so it is left out.
    fn call(&self, fixture: &Fixture, tool: &str, context: ToolContext, args: Value) -> Value {
        self.require(tool);
        let mut answer = fixture
            .run(self.registry.call(OPS_SERVER, tool, context, args))
            .unwrap_or_else(|error| panic!("{tool} raised: {error:?}"));
        if answer["success"] == true {
            answer.as_object_mut().unwrap().remove("success");
        }
        answer
    }

    /// The outcome of an accepted run, waited for as a pipeline step does.
    fn outcome(&self, fixture: &Fixture, id: Uuid) -> Value {
        let reads = CompletionReads::native(Arc::clone(&self.pool));
        fixture
            .run(self.waiter.wait(id, Some(LIMIT), &reads))
            .expect("the run settles")
    }

    /// Resumes a run that has its outcome. Its worker may still be delivering that outcome,
    /// and until it ends the tool answers that the run is active. Any other answer is returned.
    fn resume_ended(&self, fixture: &Fixture, context: &ToolContext, id: Uuid) -> Value {
        let busy = json!({
            "run_id": id,
            "status": "failed",
            "message": format!("Expansion run {id} is already active."),
        });
        let deadline = Instant::now() + LIMIT;
        loop {
            let answer = self.call(fixture, RESUME, context.clone(), json!({"run_id": id}));
            if answer != busy || Instant::now() >= deadline {
                return answer;
            }
        }
    }
}

fn context(session: Option<Uuid>, project: Uuid) -> ToolContext {
    let caller = match session {
        Some(session) => ToolCaller::Session {
            session_id: session.to_string(),
            user_id: Some(USER.to_string()),
            project_id: project.to_string(),
        },
        None => ToolCaller::ApiKey {
            user_id: USER.to_string(),
        },
    };
    ToolContext {
        session_id: session.map(|id| id.to_string()),
        project_id: Some(project.to_string()),
        machine_id: Some(MACHINE.to_string()),
        caller: Some(caller),
        ..ToolContext::default()
    }
}

/// Moves the second session to the other project and returns its context.
fn foreign(fixture: &Fixture) -> ToolContext {
    fixture.query(
        "UPDATE sessions SET project_id = $1 WHERE id = $2",
        &[&OTHER_PROJECT, &SECOND],
    );
    context(Some(SECOND), OTHER_PROJECT)
}

fn run_id(answer: &Value) -> Uuid {
    let text = answer["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no run id: {answer}"));
    Uuid::parse_str(text).expect("a run id")
}

fn subscribers(fixture: &Fixture, id: Uuid) -> Vec<Uuid> {
    fixture
        .query(
            "SELECT session_id FROM completion_subscribers WHERE completion_id = $1
             ORDER BY session_id",
            &[&id],
        )
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Every row a start, resume or cancel may write.
fn state(fixture: &Fixture) -> Value {
    fixture.query(
        "SELECT jsonb_build_object(
             'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM expansion_runs r),
             'tasks', (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM tasks t),
             'artifacts', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.task_id) FROM task_artifacts a),
             'subscribers', (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.completion_id, s.session_id)
                             FROM completion_subscribers s))",
        &[],
    )[0]
    .get(0)
}

/// A completed run of the root with one generated child.
fn seed_output(fixture: &Fixture) -> (Uuid, Uuid) {
    let child = Uuid::new_v4();
    let id = run(fixture, "completed", 0, false);
    fixture.query(
        "INSERT INTO tasks (id, project_id, parent_task_id, title, seq_num)
         VALUES ($1, $2, $3, 'Generated child', 2)",
        &[&child, &PROJECT, &ROOT],
    );
    fixture.query(
        "UPDATE expansion_runs SET created_task_ids_json = $2, task_id_map_json = $3,
                completed_at = now() WHERE id = $1",
        &[&id, &json!([child]), &json!({"1.1": child})],
    );
    fixture.query(
        "INSERT INTO task_artifacts (task_id, expansion_run_id) VALUES ($1, $2)",
        &[&ROOT, &id],
    );
    (id, child)
}

fn exists(fixture: &Fixture, task: Uuid) -> bool {
    !fixture
        .query("SELECT 1 FROM tasks WHERE id = $1", &[&task])
        .is_empty()
}

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

fn recorded(name: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(
        corpus().join(format!("{name}.json")),
    )?)?)
}

/// Puts the recorded placeholder where a generated or masked value stands.
fn mask(expected: &Value, actual: &mut Value) {
    match (expected, actual) {
        (Value::String(text), actual) if text == "@mask@" => *actual = expected.clone(),
        (Value::String(text), actual) if text.starts_with("@uuid:") => {
            assert!(
                actual
                    .as_str()
                    .is_some_and(|id| Uuid::parse_str(id).is_ok()),
                "not a generated id: {actual}"
            );
            *actual = expected.clone();
        }
        (Value::Object(expected), Value::Object(actual)) => {
            for (key, value) in expected {
                if let Some(actual) = actual.get_mut(key) {
                    mask(value, actual);
                }
            }
        }
        (Value::Array(expected), Value::Array(actual)) => {
            for (value, actual) in expected.iter().zip(actual) {
                mask(value, actual);
            }
        }
        _ => {}
    }
}

struct Case {
    checkout: tempfile::TempDir,
    context: ToolContext,
    recording: Value,
}

fn seed_case(fixture: &Fixture, name: &str) -> Result<Case> {
    let recording = recorded(name)?;
    let steps = recording["seed"].as_array().context("recorded seed")?;
    let mut sql = String::new();
    for file in steps.iter().filter_map(|step| step["sql"].as_str()) {
        sql.push_str(&fs::read_to_string(corpus().join("seeds").join(file))?);
    }
    let project = if sql.contains("INSERT INTO projects") {
        // The case names a project without a checkout. Its caller belongs to another one.
        Uuid::new_v4()
    } else {
        // Every seeded row names its own id and then its project.
        sql.split_once("VALUES ('")
            .and_then(|(_, row)| row.split("', '").nth(1))
            .and_then(|text| Uuid::parse_str(text.get(..36)?).ok())
            .context("the project of the case")?
    };
    let session = Uuid::new_v4();
    let checkout = tempfile::tempdir()?;
    let root = checkout.path().canonicalize()?;
    fixture.query(
        "INSERT INTO projects (id, name) VALUES ($1, $2)",
        &[&project, &name],
    );
    fixture.query(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
         VALUES ($1, $2, $3, 'codex', $4)",
        &[&session, &session.to_string(), &MACHINE, &project],
    );
    fixture.query(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&MACHINE, &project, &root.to_str().context("UTF-8 root")?],
    );
    fs::create_dir_all(root.join(".gobby/plans"))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": project}).to_string(),
    )?;
    for step in steps {
        if let Some(file) = step.get("file") {
            let path = root.join(file["path"].as_str().context("file path")?);
            fs::create_dir_all(path.parent().context("file folder")?)?;
            fs::write(path, file["text"].as_str().context("file text")?)?;
        } else if let Some(link) = step.get("symlink") {
            symlink(
                link["target"].as_str().context("link target")?,
                root.join(link["path"].as_str().context("link path")?),
            )?;
        }
    }
    fixture.sql(&sql);
    let session = (recording["credential"] != "operator").then_some(session);
    Ok(Case {
        context: context(session, project),
        checkout,
        recording,
    })
}

/// Puts the seeded run into the state that the recorded resume leaves while its model call is
/// held: running, without its old error, and with the recorded log.
fn hold_run(fixture: &Fixture, tools: &Tools, case: &Case) -> Result<()> {
    let id = run_id(&case.recording["invocation"]["arguments"]);
    let logs = case.recording["response"]["result"]["run"]["logs"]
        .as_array()
        .context("recorded logs")?;
    fixture.query(
        "UPDATE expansion_runs SET status = 'running', error = NULL, updated_at = now()
         WHERE id = $1",
        &[&id],
    );
    let held = fixture
        .run(tools.pool.transaction(None, async |tx| {
            for log in logs {
                let message = log["message"].as_str().context("recorded message")?;
                expansion_runs::append_log(tx, id, "info", message, log["extra"].clone()).await?;
            }
            anyhow::Ok(expansion_runs::get(tx, id).await?)
        }))?
        .context("the held run")?;
    assert_eq!(held.status, ExpansionStatus::Running);
    assert_eq!(held.error, None);
    assert_eq!(
        held.logs
            .as_ref()
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        logs.len()
    );
    Ok(())
}

/// The recorded answer, with the differences of the native tools applied by case.
fn expected(name: &str, case: &Case) -> Value {
    let refused = |text: &str| json!({"error": text});
    match name.trim_start_matches("catalog_plans_mcp_") {
        // The runtime opens plan files without following links.
        "start_expansion_run_symlinked_plan_file_accepted" => {
            refused("Plan file path contains a symlink")
        }
        // Python answers `running` for a run it cannot start again.
        "resume_expansion_run_cancelled_run" => json!({
            "run_id": case.recording["invocation"]["arguments"]["run_id"],
            "status": "cancelled",
        }),
        _ => {
            let response = &case.recording["response"];
            if let Some(result) = response.get("result") {
                return result.clone();
            }
            let text = response["error"]
                .as_str()
                .unwrap_or_default()
                .replace("21000000-0000-4000-8000-000000000002", &MACHINE.to_string());
            match response.get("error_type") {
                // The tool itself answers `success` with a checkout refusal.
                Some(kind) => json!({"success": false, "error": text, "error_type": kind}),
                None => refused(&text),
            }
        }
    }
}

#[test]
fn the_tools_are_dormant_and_described_as_recorded() -> Result<()> {
    let fixture = fixture();
    let tools = Tools::new(&fixture)?;
    let production = production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::clone(&tools.pool),
        services: &mut Extensions::new(),
        worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
    })?;
    let listing = recorded("tasks_mcp_list_tools_gobby_tasks_ops")?;
    let listing = listing["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .context("recorded listing")?;
    let properties = |tool| match tool {
        START => vec![
            "auto_apply",
            "force_new",
            "model",
            "plan_file",
            "project",
            "provider",
            "reset_output",
            "subscribe_caller",
            "task_id",
        ],
        _ => vec!["run_id"],
    };
    for tool in [START, RESUME, CANCEL] {
        tools.require(tool);
        assert!(production.tool(OPS_SERVER, tool).is_none(), "{tool}");
        let native = tools.registry.tool(OPS_SERVER, tool).unwrap();
        let brief = &listing
            .iter()
            .find(|entry| entry["name"] == tool)
            .context("recorded tool")?["brief"];
        assert_eq!(brief.as_str(), native.brief(), "{tool}");
        assert!(!native.read_only(), "{tool}");
        let schema = native.input_schema();
        let mut names: Vec<_> = schema["properties"]
            .as_object()
            .context("properties")?
            .keys()
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        assert_eq!(names, properties(tool), "{tool}");
        let required = if tool == START { "task_id" } else { "run_id" };
        assert_eq!(schema["required"], json!([required]), "{tool}");
    }
    Ok(())
}

/// The recorded answers, and for an accepted start the row it wrote. The scheduled cancel
/// case holds a model call open in Python. Here its run is put into the same state but has
/// no worker, so this row does not prove that a cancel stops a live model call.
#[test]
fn the_recorded_cases_replay() -> Result<()> {
    let fixture = fixture();
    let tools = Tools::new(&fixture)?;
    let mut names: Vec<String> = fs::read_dir(corpus())?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|file| file.strip_suffix(".json").map(str::to_owned))
        .filter(|name| {
            [START, RESUME, CANCEL]
                .iter()
                .any(|tool| name.starts_with(&format!("catalog_plans_mcp_{tool}_")))
        })
        .collect();
    names.sort();
    assert_eq!(names.len(), 28);
    let mut wrong = Vec::new();
    for name in &names {
        let case = seed_case(&fixture, name).with_context(|| name.clone())?;
        let mut seed = case.recording["seed"].as_array().into_iter().flatten();
        if seed.any(|step| step.get("wait_held").is_some()) {
            hold_run(&fixture, &tools, &case).with_context(|| name.clone())?;
        }
        let invocation = &case.recording["invocation"];
        let root = case.checkout.path().canonicalize()?;
        let args = serde_json::from_str(
            &invocation["arguments"]
                .to_string()
                .replace("@checkout@", root.to_str().context("UTF-8 root")?),
        )?;
        let tool = invocation["tool"].as_str().context("recorded tool")?;
        let mut actual = tools.call(&fixture, tool, case.context.clone(), args);
        if let Some(options) = actual
            .pointer_mut("/run/options")
            .and_then(Value::as_object_mut)
        {
            // The runtime keeps the checkout it admitted the plan in.
            options.remove("plan_checkout");
        }
        if tool == START && actual["reused"] == false {
            let rows = fixture.query(
                "SELECT jsonb_build_object('parent', parent_task_id, 'plan', plan_file,
                        'source', input_source, 'session', triggering_session_id)
                 FROM expansion_runs WHERE id = $1",
                &[&run_id(&actual)],
            );
            assert_eq!(
                rows[0].get::<_, Value>(0),
                json!({
                    "parent": actual["run"]["parent_task_id"],
                    "plan": actual["run"]["plan_file"],
                    "source": actual["run"]["input_source"],
                    "session": case.context.session_id,
                }),
                "{name}"
            );
        }
        let expected = expected(name, &case);
        mask(&expected, &mut actual);
        if actual != expected {
            wrong.push(format!("{name}\n  native {actual}\n  python {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

#[test]
fn a_session_of_another_project_starts_resumes_and_cancels() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let (_, child) = seed_output(&fixture);
    let tools = Tools::new(&fixture)?;
    let caller = foreign(&fixture);

    let started = tools.call(
        &fixture,
        START,
        caller.clone(),
        json!({"task_id": "#1", "project": PROJECT, "auto_apply": false, "reset_output": true}),
    );
    let id = run_id(&started);
    assert_eq!(started["reused"], false);
    assert_eq!(started["run"]["project_id"], json!(PROJECT));
    assert_eq!(started["run"]["triggering_session_id"], json!(SECOND));
    assert_eq!(subscribers(&fixture, id), [SECOND]);
    assert!(!exists(&fixture, child));
    assert_eq!(tools.outcome(&fixture, id)["status"], "compiled");

    let waiting = run(&fixture, "running", 0, false);
    let cancelled = tools.call(&fixture, CANCEL, caller.clone(), json!({"run_id": waiting}));
    assert_eq!(cancelled["run"]["status"], "cancelled");

    let pending = run(&fixture, "pending", 0, false);
    let resumed = tools.call(&fixture, RESUME, caller, json!({"run_id": pending}));
    assert_eq!(resumed, json!({"run_id": pending, "status": "running"}));
    // The worker has nothing to compile without a model, and settles the run once.
    assert_eq!(tools.outcome(&fixture, pending)["status"], "failed");
    Ok(())
}

#[test]
fn a_call_without_a_session_can_only_cancel() -> Result<()> {
    let fixture = fixture();
    let id = run(&fixture, "running", 0, false);
    let (_, child) = seed_output(&fixture);
    let tools = Tools::new(&fixture)?;
    let caller = context(None, PROJECT);
    let before = state(&fixture);
    for (tool, args) in [
        (START, json!({"task_id": "#1", "reset_output": true})),
        (RESUME, json!({"run_id": id})),
    ] {
        assert_eq!(
            tools.call(&fixture, tool, caller.clone(), args),
            json!({"error": NO_SESSION}),
            "{tool}"
        );
        assert_eq!(state(&fixture), before, "{tool}");
    }
    assert!(exists(&fixture, child));

    let answer = tools.call(&fixture, CANCEL, caller, json!({"run_id": id}));
    assert_eq!(answer["run"]["status"], "cancelled");
    assert_eq!(
        row(&fixture, id),
        (
            "cancelled".into(),
            Some("Expansion run cancelled by user".into()),
            true
        )
    );
    Ok(())
}

/// A missing session is no authority. A cancel takes a verified operator, session or run.
#[test]
fn an_unverified_caller_is_refused_without_a_write() -> Result<()> {
    let fixture = fixture();
    let id = run(&fixture, "running", 0, false);
    let tools = Tools::new(&fixture)?;
    let before = state(&fixture);
    let named = ToolContext {
        caller: None,
        ..context(Some(FIRST), PROJECT)
    };
    let nameless = ToolContext {
        caller: None,
        ..context(None, PROJECT)
    };
    let unbound = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
        ..context(None, PROJECT)
    };
    for (tool, caller, args) in [
        (START, named.clone(), json!({"task_id": "#1"})),
        (RESUME, named.clone(), json!({"run_id": id})),
        (CANCEL, named, json!({"run_id": id})),
        (CANCEL, nameless, json!({"run_id": id})),
        (CANCEL, unbound, json!({"run_id": id})),
    ] {
        tools.require(tool);
        let refused = fixture.run(tools.registry.call(OPS_SERVER, tool, caller, args));
        assert!(
            matches!(&refused, Err(ToolError::Failed { code, .. }) if code == "PERMISSION_DENIED"),
            "{tool}: {refused:?}"
        );
        assert_eq!(state(&fixture), before, "{tool}");
    }
    Ok(())
}

/// A pipeline step calls the tools in process, under its run's session or under none.
#[test]
fn a_pipeline_step_reaches_each_tool() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let tools = Tools::new(&fixture)?;
    for tool in [START, RESUME, CANCEL] {
        tools.require(tool);
    }
    let policy = Arc::new(CountingPolicy(Arc::default())) as Arc<dyn PreDispatch>;
    let native = [START, RESUME, CANCEL].map(|t| (ToolKey::new(OPS_SERVER, t), Backend::Native));
    let entry = Arc::new(CallEntry::new(
        Arc::new(NativeTools::new(
            registry(&tools.pool, &tools.waiter, Arc::new(Allowing))?,
            BackendTable::new(native, Some(policy)).expect("native entries with a policy"),
            Arc::new(NoSessions),
        )),
        Arc::new(Registry::new()),
        Arc::new(NoUpstream),
    ));
    let launchers = Launchers::new(Some(api_key_launcher()));
    let host = PipelineToolHost::new(entry, Arc::clone(&tools.pool), Arc::new(launchers));
    let step = running(&fixture);
    let answer = |tool, args, session| {
        let reply = fixture.run(host.call(step_call(OPS_SERVER, tool, args, step, session)));
        match reply {
            Ok(ToolReply::Value(value)) => value,
            _ => panic!("{tool} gave no answer"),
        }
    };

    let started = answer(
        START,
        json!({"task_id": "#1", "auto_apply": false}),
        Some(FIRST),
    );
    let id = run_id(&started);
    assert_eq!(started["run"]["triggering_session_id"], json!(FIRST));
    assert_eq!(subscribers(&fixture, id), [FIRST]);
    assert_eq!(tools.outcome(&fixture, id)["status"], "compiled");

    let pending = run(&fixture, "pending", 0, false);
    let resumed = answer(RESUME, json!({"run_id": pending}), Some(FIRST));
    assert_eq!(resumed["status"], "running");
    assert_eq!(tools.outcome(&fixture, pending)["status"], "failed");

    let waiting = run(&fixture, "running", 0, false);
    let cancelled = answer(CANCEL, json!({"run_id": waiting}), None);
    assert_eq!(cancelled["run"]["status"], "cancelled");
    Ok(())
}

struct NoCommands;

impl CommandRunner for NoCommands {
    fn run(&self, _: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        panic!("the contract expansion fixture must not execute a command")
    }
}

struct ExpansionPipelineTools {
    native: PipelineToolHost,
    qa_requests: AtomicUsize,
}

impl ToolHost for ExpansionPipelineTools {
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolReply, ToolCallFailure>> {
        if call.server == "gobby-agents" && call.tool == "spawn_agent" {
            self.qa_requests.fetch_add(1, Ordering::Relaxed);
            return Box::pin(async { Ok(ToolReply::Value(json!({"success": true}))) });
        }
        self.native.call(call)
    }
}

#[test]
fn a_contract_expansion_pipeline_reaches_qa_after_native_validation() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let definition = decode_definition_yaml(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../src/gobby/install/shared/workflows/pipelines/expand-task.yaml",
    )))
    .map_err(anyhow::Error::msg)?;
    let definition = model::normalize(definition)?;
    let pool = pool(&fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let (runtime, _) = runtime(&pool, &waiter);
    let config = config_channel(ConfigEpoch::unpublished()).1;
    let mut fragments =
        candidate_fragments(Arc::clone(&pool), runtime, Arc::new(Allowing), MACHINE);
    fragments.extend(expansion_candidate_fragments(
        Arc::clone(&pool),
        Arc::new(Allowing),
        config,
    ));
    let native = definition["steps"]
        .as_array()
        .context("pipeline steps")?
        .iter()
        .filter_map(|step| {
            let mcp = &step["mcp"];
            let tool = mcp["tool"].as_str()?;
            (mcp["server"] == OPS_SERVER).then(|| (ToolKey::new(OPS_SERVER, tool), Backend::Native))
        });
    let policy = Arc::new(CountingPolicy(Arc::default())) as Arc<dyn PreDispatch>;
    let entry = Arc::new(CallEntry::new(
        Arc::new(
            NativeTools::new(
                ToolRegistry::new(compose(fragments))?,
                BackendTable::new(native, Some(policy))?,
                Arc::new(NoSessions),
            )
            .with_machine(Some(MACHINE.to_string())),
        ),
        Arc::new(Registry::new()),
        Arc::new(NoUpstream),
    ));
    let tools = Arc::new(ExpansionPipelineTools {
        native: PipelineToolHost::new(
            entry,
            Arc::clone(&pool),
            Arc::new(Launchers::new(Some(api_key_launcher()))),
        ),
        qa_requests: AtomicUsize::new(0),
    });
    let executor = Executor::new(
        fixture.store(),
        StepRenderer::new(Some(Arc::new(Templates::new()))).with_env(Vec::new()),
        Arc::new(ApprovalManager::new(fixture.store())),
        Arc::new(NoCommands),
        FIRST,
    )
    .with_tool_host(tools.clone())
    .with_wait_host(Arc::new(super::super::host(
        &waiter,
        CompletionReads::native(pool),
    )));
    let inputs =
        super::super::object(json!({"task_id": "#1", "plan_file": PLAN_PATH, "wait_timeout": 30}));
    let mut request = ExecuteRequest::new(definition, inputs, PROJECT, LauncherScope::unbound());
    request.session_id = Some(FIRST);
    let result = fixture.run(executor.execute(request))?;
    assert_eq!(result.status, ExecutionStatus::Completed);
    let outputs = result.outputs_json.context("pipeline outputs")?;
    assert_eq!(outputs["status"], "completed", "{outputs}");
    assert_eq!(
        outputs["validation"]["compiled"]["valid"], true,
        "{outputs}"
    );
    assert_eq!(outputs["validation"]["applied"]["valid"], true, "{outputs}");
    assert_eq!(outputs["coverage"]["ok"], true, "{outputs}");
    assert_eq!(
        outputs["created_task_ids"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(tools.qa_requests.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn unknown_targets_are_refused_without_a_write() -> Result<()> {
    let fixture = fixture();
    seed_output(&fixture);
    let tools = Tools::new(&fixture)?;
    let caller = context(Some(FIRST), PROJECT);
    let missing = Uuid::from_u128(0xdead);
    let before = state(&fixture);
    for (tool, args, text) in [
        (
            START,
            json!({"task_id": "#1", "project": "no-such-project", "reset_output": true}),
            "Project not found: no-such-project".to_owned(),
        ),
        (
            START,
            json!({"task_id": "#9", "reset_output": true}),
            "Task not found: Task #9 not found in project".to_owned(),
        ),
        (
            RESUME,
            json!({"run_id": missing}),
            format!("Expansion run {missing} not found"),
        ),
        (
            CANCEL,
            json!({"run_id": missing}),
            format!("Expansion run {missing} not found"),
        ),
    ] {
        assert_eq!(
            tools.call(&fixture, tool, caller.clone(), args),
            json!({"error": text})
        );
        assert_eq!(state(&fixture), before, "{text}");
    }
    Ok(())
}

/// The stale sweep runs between the preflight and the write. A trigger on it moves the task.
#[test]
fn a_task_that_leaves_the_project_before_the_write_gets_no_run() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    run(&fixture, "running", 60, false);
    fixture.sql(&format!(
        "CREATE FUNCTION move_expansion_task() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           UPDATE tasks SET project_id = '{OTHER_PROJECT}' WHERE id = NEW.parent_task_id;
           RETURN NULL;
         END $$;
         CREATE TRIGGER move_expansion_task AFTER UPDATE ON expansion_runs
         FOR EACH ROW WHEN (NEW.status = 'failed') EXECUTE FUNCTION move_expansion_task();"
    ));
    let tools = Tools::new(&fixture)?;
    let answer = tools.call(
        &fixture,
        START,
        context(Some(FIRST), PROJECT),
        json!({"task_id": "#1", "plan_file": PLAN_PATH}),
    );
    assert_eq!(answer, json!({"error": "Expansion task not found"}));
    let moved = fixture.query("SELECT project_id FROM tasks WHERE id = $1", &[&ROOT]);
    assert_eq!(moved[0].get::<_, Uuid>(0), OTHER_PROJECT);
    assert_eq!(fixture.query("SELECT id FROM expansion_runs", &[]).len(), 1);
    assert!(
        fixture
            .query("SELECT 1 FROM completion_subscribers", &[])
            .is_empty()
    );
    Ok(())
}

/// Starts an expansion of `#1` beside `fixture`'s open transaction and returns once a
/// statement waits for a lock that transaction holds.
fn start_behind(
    fixture: &Fixture,
    tools: Tools,
) -> Result<tokio::task::JoinHandle<std::result::Result<Value, ToolError>>> {
    let blocker: i32 = fixture.query("SELECT pg_backend_pid()", &[])[0].get(0);
    let registry = tools.registry;
    let start = fixture.spawn(async move {
        registry
            .call(
                OPS_SERVER,
                START,
                context(Some(FIRST), PROJECT),
                json!({"task_id": "#1", "plan_file": PLAN_PATH}),
            )
            .await
    });

    let blocked = fixture.run(async {
        tokio::time::timeout(LIMIT, async {
            loop {
                let waiting: bool = tools
                    .pool
                    .transaction(None, async |tx| {
                        tx.query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                             WHERE $1 = ANY(pg_blocking_pids(pid))) AS waiting",
                            &[&blocker],
                        )
                        .await?
                        .try_get(0)
                        .map_err(gobby_core::postgres_pool::TransactionError::from)
                    })
                    .await?;
                if waiting {
                    return Ok::<_, gobby_core::postgres_pool::TransactionError>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
    });
    if !matches!(blocked, Ok(Ok(()))) {
        fixture.sql("ROLLBACK");
        anyhow::bail!("start never waited for the held lock: {blocked:?}");
    }
    Ok(start)
}

#[test]
fn stale_sweep_checks_the_parent_again_under_its_lock() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let id = run(&fixture, "running", 60, false);
    let before = row(&fixture, id);
    let tools = Tools::new(&fixture)?;

    // Admission still reads the old project, because the move is not committed yet.
    fixture.sql("BEGIN");
    fixture.query(
        "UPDATE tasks SET project_id = $1 WHERE id = $2",
        &[&OTHER_PROJECT, &ROOT],
    );
    let start = start_behind(&fixture, tools)?;
    fixture.sql("COMMIT");

    let answer = fixture.run(start)?.expect("the tool answers");
    assert_eq!(
        row(&fixture, id),
        before,
        "stale sweep wrote after the parent left the admitted project"
    );
    assert_eq!(answer["error"], "Expansion task not found", "{answer}");
    assert_eq!(fixture.query("SELECT id FROM expansion_runs", &[]).len(), 1);
    assert!(
        fixture
            .query("SELECT 1 FROM completion_subscribers", &[])
            .is_empty()
    );
    Ok(())
}

/// Apply locks the parent before the run, so the sweep must too. The start itself still passes.
#[test]
fn stale_sweep_locks_the_parent_before_the_run_and_the_start_is_accepted() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let id = run(&fixture, "running", 60, false);
    let tools = Tools::new(&fixture)?;

    fixture.sql("BEGIN");
    fixture.query(
        "SELECT id FROM expansion_runs WHERE id = $1 FOR UPDATE",
        &[&id],
    );
    let start = start_behind(&fixture, tools)?;
    let unlocked = fixture.query(
        "SELECT id FROM tasks WHERE id = $1 FOR NO KEY UPDATE SKIP LOCKED",
        &[&ROOT],
    );
    fixture.sql("COMMIT");

    let answer = fixture.run(start)?.expect("the tool answers");
    assert!(
        unlocked.is_empty(),
        "the sweep waited for the run without holding its parent"
    );
    assert_eq!(answer["reused"], false, "{answer}");
    assert_ne!(run_id(&answer), id);
    let swept = fixture.query(
        "SELECT status, error FROM expansion_runs WHERE id = $1",
        &[&id],
    );
    assert_eq!(swept[0].get::<_, String>(0), "failed");
    assert_eq!(
        swept[0].get::<_, String>(1),
        "Expansion run exceeded stale timeout (30m)"
    );
    Ok(())
}

#[test]
fn a_start_without_a_subscriber_still_ends_a_wait() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let tools = Tools::new(&fixture)?;
    let answer = tools.call(
        &fixture,
        START,
        context(Some(FIRST), PROJECT),
        json!({"task_id": "#1", "auto_apply": false, "subscribe_caller": false}),
    );
    let id = run_id(&answer);
    assert_eq!(answer["status"], "running");
    assert!(subscribers(&fixture, id).is_empty());
    assert_eq!(tools.outcome(&fixture, id)["status"], "compiled");
    Ok(())
}

/// The sequence advances only when the insert finds the child deleted, and keeps its value when
/// the transaction rolls back.
#[test]
fn a_start_refused_after_the_reset_keeps_the_old_output() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let (_, child) = seed_output(&fixture);
    fixture.sql(
        "CREATE SEQUENCE inserts_after_reset;
         CREATE FUNCTION refuse_expansion_run() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF EXISTS (SELECT 1 FROM tasks WHERE title = 'Generated child')
           THEN RAISE EXCEPTION 'the run was created before the reset'; END IF;
           PERFORM nextval('inserts_after_reset');
           RAISE EXCEPTION 'synthetic refusal after the reset';
         END $$;
         CREATE TRIGGER refuse_expansion_run BEFORE INSERT ON expansion_runs
         FOR EACH ROW EXECUTE FUNCTION refuse_expansion_run();",
    );
    let tools = Tools::new(&fixture)?;
    let before = state(&fixture);
    let answer = tools.call(
        &fixture,
        START,
        context(Some(FIRST), PROJECT),
        json!({"task_id": "#1", "reset_output": true}),
    );
    assert!(answer["error"].is_string(), "{answer}");
    let reached = fixture.query("SELECT is_called FROM inserts_after_reset", &[]);
    assert!(
        reached[0].get::<_, bool>(0),
        "no insert followed the reset: {answer}"
    );
    assert!(exists(&fixture, child));
    assert_eq!(state(&fixture), before);
    Ok(())
}

/// Python resets before it looks for an active run, so there the reused run loses the output.
#[test]
fn reusing_an_active_run_keeps_the_old_output() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let (_, child) = seed_output(&fixture);
    let active = run(&fixture, "running", 0, false);
    let tools = Tools::new(&fixture)?;
    let answer = tools.call(
        &fixture,
        START,
        context(Some(FIRST), PROJECT),
        json!({"task_id": "#1", "reset_output": true}),
    );
    assert_eq!(answer["reused"], true);
    assert_eq!(run_id(&answer), active);
    assert!(exists(&fixture, child));
    Ok(())
}

/// The reset deletes the root's only child. Applying new work leaves the root open.
#[test]
fn a_start_with_reset_replaces_the_old_output() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let (_, child) = seed_output(&fixture);
    let tools = Tools::new(&fixture)?;
    let answer = tools.call(
        &fixture,
        START,
        context(Some(FIRST), PROJECT),
        json!({"task_id": "#1", "reset_output": true}),
    );
    let id = run_id(&answer);
    assert_eq!(tools.outcome(&fixture, id)["status"], "completed");
    assert!(!exists(&fixture, child));
    let children = fixture.query("SELECT id FROM tasks WHERE parent_task_id = $1", &[&ROOT]);
    assert_eq!(children.len(), 1);
    let root = fixture.query(
        "SELECT closed_at IS NULL FROM tasks WHERE id = $1",
        &[&ROOT],
    );
    assert!(root[0].get::<_, bool>(0));
    Ok(())
}

/// The caller goes away after the commit, while the close of the parent that lost its last
/// child is still being evaluated.
#[test]
fn a_start_whose_caller_goes_away_still_gets_its_worker() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let (old, child) = seed_output(&fixture);
    let vacated = Uuid::new_v4();
    fixture.query(
        "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'Other parent', 3)",
        &[&vacated, &PROJECT],
    );
    fixture.query(
        "UPDATE tasks SET parent_task_id = $1 WHERE id = $2",
        &[&vacated, &child],
    );
    let held = Arc::new(Held::default());
    let tools = Tools::closing_by(&fixture, held.clone())?;
    tools.require(START);
    fixture.run(async {
        let start = tools.registry.call(
            OPS_SERVER,
            START,
            context(Some(FIRST), PROJECT),
            json!({"task_id": "#1", "reset_output": true}),
        );
        tokio::select! {
            answer = start => panic!("the start ended before the close: {answer:?}"),
            () = held.entered.notified() => {}
        }
    });
    let runs = fixture.query(
        "SELECT id, status FROM expansion_runs WHERE id <> $1",
        &[&old],
    );
    assert_eq!(runs.len(), 1);
    let id: Uuid = runs[0].get(0);
    assert_eq!(runs[0].get::<_, String>(1), "pending");

    // The worker's place is taken until the close ends, so a resume starts nothing.
    let before = state(&fixture);
    let resumed = tools.call(
        &fixture,
        RESUME,
        context(Some(FIRST), PROJECT),
        json!({"run_id": id}),
    );
    assert_eq!(
        resumed,
        json!({
            "run_id": id,
            "status": "pending",
            "message": format!("Expansion run {id} is already active."),
        })
    );
    assert_eq!(state(&fixture), before);

    held.release.notify_one();
    assert_eq!(tools.outcome(&fixture, id)["status"], "completed");
    assert!(!exists(&fixture, child));
    let closed = fixture.query(
        "SELECT closed_at IS NOT NULL FROM tasks WHERE id = $1",
        &[&vacated],
    );
    assert!(closed[0].get::<_, bool>(0));
    Ok(())
}

/// A lock on the removal of its subscriber holds the worker of a failed run in its delivery.
#[test]
fn resume_leaves_a_failed_run_to_its_active_worker() -> Result<()> {
    let fixture = fixture();
    fixture.sql(
        "CREATE FUNCTION hold_expansion_delivery() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM pg_advisory_xact_lock(27583);
           RETURN OLD;
         END $$;
         CREATE TRIGGER hold_expansion_delivery BEFORE DELETE ON completion_subscribers
         FOR EACH ROW EXECUTE FUNCTION hold_expansion_delivery();
         SELECT pg_advisory_lock(27583);",
    );
    let id = run(&fixture, "pending", 0, false);
    let tools = Tools::new(&fixture)?;
    let caller = context(Some(FIRST), PROJECT);
    let resume = || tools.call(&fixture, RESUME, caller.clone(), json!({"run_id": id}));
    let running = json!({"run_id": id, "status": "running"});
    assert_eq!(resume(), running);
    assert_eq!(tools.outcome(&fixture, id)["status"], "failed");

    let before = state(&fixture);
    let busy = json!({
        "run_id": id,
        "status": "failed",
        "message": format!("Expansion run {id} is already active."),
    });
    assert_eq!(resume(), busy);
    assert_eq!(state(&fixture), before);

    fixture.sql("SELECT pg_advisory_unlock(27583)");
    assert_eq!(tools.resume_ended(&fixture, &caller, id), running);
    Ok(())
}

#[test]
fn resume_runs_a_failed_run_without_a_spec_again() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let id = run(&fixture, "failed", 0, false);
    fixture.query(
        "UPDATE expansion_runs SET input_source = 'plan', plan_file = $2, completed_at = now()
         WHERE id = $1",
        &[&id, &PLAN_PATH],
    );
    let tools = Tools::new(&fixture)?;
    let answer = tools.call(
        &fixture,
        RESUME,
        context(Some(FIRST), PROJECT),
        json!({"run_id": id}),
    );
    assert_eq!(answer, json!({"run_id": id, "status": "running"}));
    assert_eq!(tools.outcome(&fixture, id)["status"], "compiled");
    assert_eq!(row(&fixture, id), ("compiled".into(), None, false));
    Ok(())
}

/// The provider of this fixture panics, so an applied run made no model call. Python creates
/// the tasks here too, but its run never lists them. The retry keeps the checkout the run
/// was admitted in, whoever resumes it.
#[test]
fn resume_applies_a_failed_run_that_has_a_spec() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let tools = Tools::new(&fixture)?;
    let compiled = tools.call(
        &fixture,
        START,
        context(Some(FIRST), PROJECT),
        json!({"task_id": "#1", "auto_apply": false}),
    );
    let id = run_id(&compiled);
    assert_eq!(tools.outcome(&fixture, id)["status"], "compiled");
    fixture.query(
        "UPDATE expansion_runs SET status = 'failed', error = 'Expansion apply failed',
                completed_at = now(), options_json = options_json || '{\"auto_apply\": true}'
         WHERE id = $1",
        &[&id],
    );
    let options = || -> Value {
        fixture.query(
            "SELECT options_json FROM expansion_runs WHERE id = $1",
            &[&id],
        )[0]
        .get(0)
    };
    let admitted = options();
    assert!(admitted["plan_checkout"].is_object() || admitted["plan_checkout"].is_string());

    let caller = foreign(&fixture);
    let answer = tools.resume_ended(&fixture, &caller, id);
    assert_eq!(answer, json!({"run_id": id, "status": "running"}));
    assert_eq!(tools.outcome(&fixture, id)["status"], "completed");
    assert_eq!(options(), admitted);
    let created: Value = fixture.query(
        "SELECT created_task_ids_json FROM expansion_runs WHERE id = $1",
        &[&id],
    )[0]
    .get(0);
    let children = fixture.query("SELECT id FROM tasks WHERE parent_task_id = $1", &[&ROOT]);
    assert_eq!(children.len(), 1);
    assert_eq!(created, json!([children[0].get::<_, Uuid>(0)]));
    Ok(())
}

/// Output of another run blocks the apply, so a retry cannot create the tasks twice.
#[test]
fn resume_does_not_apply_over_existing_output() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let tools = Tools::new(&fixture)?;
    let caller = context(Some(FIRST), PROJECT);
    let compiled = tools.call(
        &fixture,
        START,
        caller.clone(),
        json!({"task_id": "#1", "auto_apply": false}),
    );
    let id = run_id(&compiled);
    assert_eq!(tools.outcome(&fixture, id)["status"], "compiled");
    let (_, child) = seed_output(&fixture);
    fixture.query(
        "UPDATE expansion_runs SET status = 'failed', error = 'Expansion apply failed',
                completed_at = now(), options_json = options_json || '{\"auto_apply\": true}'
         WHERE id = $1",
        &[&id],
    );

    let answer = tools.resume_ended(&fixture, &caller, id);
    assert_eq!(answer, json!({"run_id": id, "status": "running"}));
    assert_eq!(tools.outcome(&fixture, id)["status"], "failed");
    let children = fixture.query("SELECT id FROM tasks WHERE parent_task_id = $1", &[&ROOT]);
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].get::<_, Uuid>(0), child);
    Ok(())
}

#[test]
fn resume_leaves_a_cancelled_run_alone() -> Result<()> {
    let fixture = fixture();
    let id = run(&fixture, "cancelled", 0, true);
    let tools = Tools::new(&fixture)?;
    let before = state(&fixture);
    let answer = tools.call(
        &fixture,
        RESUME,
        context(Some(FIRST), PROJECT),
        json!({"run_id": id}),
    );
    assert_eq!(answer, json!({"run_id": id, "status": "cancelled"}));
    assert_eq!(state(&fixture), before);
    Ok(())
}
