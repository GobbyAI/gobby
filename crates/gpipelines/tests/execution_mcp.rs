//! The execution tools and the exposed pipelines, replayed against Python's recordings
//! `runtime.json` and `tools.json` of `tests/contracts/pipeline_execution`.
//!
//! A recorded reply is compared whole. Generated ids and timestamps become markers on both sides.

mod executor_support;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_pipelines::executions::{ExecutionStatus, PipelineExecution, StepStatus};
use gobby_pipelines::executor::{BoxFuture, Executor, PipelineLoader};
use gobby_pipelines::mcp::PipelineDefinitionTools;
use gobby_pipelines::mcp::executions::{
    ExecutionControl, ExecutionToolPorts, MachineOwners, PipelineExecutionTools,
};
use gobby_pipelines::resolve::{discover, resolve};
use gobby_pipelines::runs::{ChildRun, MachineOwner, RunControl, RunHost, RunPorts};
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, ListDefinitions, PipelineStore};
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

use executor_support::{
    CALLER, CHILD, Delivery, Fixture, Log, MACHINE, ORIGIN, PROJECT, Runner, SYSTEM, Sessions,
    USER, exit, renderer,
};

const SERVER: &str = "gobby-workflows";
const EXPOSED: &str = "pipeline:";
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0002);
const MISSING: &str = "44450000-0000-4000-8000-000000000004";
/// The projects of the recording, and the fixture's that stand for them.
const RECORDED_PROJECTS: [(&str, Uuid); 2] = [
    ("44450000-0000-4000-8000-000000000001", PROJECT),
    ("44450000-0000-4000-8000-000000000002", OTHER_PROJECT),
];

fn runtime() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/contracts/pipeline_execution/runtime.json"
    ))
    .expect("runtime.json")
}

fn tools() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/contracts/pipeline_execution/tools.json"
    ))
    .expect("tools.json")
}

struct Host;

impl RunHost for Host {
    fn lineage(&self, session: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>> {
        Box::pin(async move { Ok(vec![ORIGIN, session]) })
    }
    fn session_machine(&self, _session: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>> {
        Box::pin(async { Ok(Some(MACHINE)) })
    }
    fn child_runs(&self, _session: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn kill(&self, _run: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

/// `USER` owns every machine of the fixture, and any other user none. Records who was asked for.
#[derive(Default)]
struct Owners(Mutex<Vec<Option<String>>>);

struct Owner(bool);

impl MachineOwners for Owners {
    fn owner(&self, user_id: Option<&str>) -> Arc<dyn MachineOwner> {
        self.0.lock().unwrap().push(user_id.map(str::to_owned));
        Arc::new(Owner(user_id == Some(USER.to_string().as_str())))
    }
}

impl MachineOwner for Owner {
    fn require_owned(&self, _machine: Uuid) -> BoxFuture<'_, Result<(), &'static str>> {
        let owned = self.0;
        Box::pin(async move { owned.then_some(()).ok_or("machine_not_owned") })
    }
}

/// Loads definitions from the hub, so a change after the start is seen as a daemon sees it.
struct HubLoader(Arc<PipelineStore>);

impl PipelineLoader for HubLoader {
    fn load_pipeline<'a>(
        &'a self,
        name: &'a str,
        project_id: Uuid,
    ) -> BoxFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            let rows = self
                .0
                .list(ListDefinitions {
                    project_id: Some(project_id),
                    ..ListDefinitions::default()
                })
                .await
                .map_err(|error| error.to_string())?;
            resolve(&rows, name, Some(project_id)).map_err(|error| error.message().to_owned())
        })
    }
}

struct Rig {
    fx: Fixture,
    definitions: Arc<PipelineStore>,
    control: Arc<RunControl>,
    sessions: Arc<Sessions>,
    owners: Arc<Owners>,
    registry: Arc<ToolRegistry>,
}

impl Rig {
    fn new(definitions: &[Value]) -> Option<Self> {
        Some(Self::over(Fixture::new()?, definitions))
    }

    fn over(fx: Fixture, definitions: &[Value]) -> Self {
        Self::deciding_for(PROJECT, fx, definitions)
    }

    /// A rig whose executor decides the approvals of `project`.
    fn deciding_for(project: Uuid, fx: Fixture, definitions: &[Value]) -> Self {
        fx.sql(&format!(
            "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'other project')"
        ));
        let store = Arc::new(PipelineStore::from_shared_pool(fx.pool()));
        for definition in definitions {
            seed(&fx, &store, None, true, definition);
        }
        let runner = Runner::with(&[
            (
                "synthetic echo synthetic-label",
                exit(0, "synthetic-label", ""),
            ),
            ("synthetic retry", exit(7, "", "synthetic retry failure")),
            ("synthetic echo approved", exit(0, "approved", "")),
        ]);
        let loader = Arc::new(HubLoader(Arc::clone(&store)));
        let sessions = Sessions::new();
        let delivery = Arc::new(Delivery {
            log: Arc::new(Log::default()),
        });
        let approvals = Arc::new(fx.manager());
        let store_of_runs = fx.store_for(Some(project));
        let executor = Executor::new(store_of_runs, renderer(), approvals, runner, SYSTEM)
            .with_loader(loader.clone())
            .with_sessions(sessions.clone())
            .with_delivery(delivery.clone());
        let control = Arc::new(RunControl::new(
            fx.pool(),
            RunPorts {
                machine_id: MACHINE,
                executor,
                loader,
                sessions: sessions.clone(),
                delivery,
                host: Arc::new(Host),
            },
        ));
        let owners = Arc::new(Owners::default());
        let mut rig = Self {
            fx,
            definitions: store,
            control,
            sessions,
            owners,
            registry: Arc::new(ToolRegistry::new(Vec::new()).expect("empty registry")),
        };
        rig.start();
        rig
    }

    /// Builds the registry as a daemon start does.
    fn start(&mut self) {
        let rows = self
            .fx
            .run(self.definitions.list(ListDefinitions::default()))
            .expect("definitions at the start");
        let family = PipelineExecutionTools::new(
            ExecutionToolPorts {
                pool: self.fx.pool(),
                control: ExecutionControl::Ready(self.control.clone()),
                owners: self.owners.clone(),
            },
            discover(&rows, None),
        );
        let definitions = PipelineDefinitionTools::new(self.definitions.clone());
        self.registry = Arc::new(
            ToolRegistry::new(vec![Box::new(definitions), Box::new(family)])
                .expect("the execution tools join the definition tools"),
        );
    }

    fn try_call(
        &self,
        tool: &str,
        context: ToolContext,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        self.fx
            .run(self.registry.call(SERVER, tool, context, arguments))
    }

    fn call(&self, tool: &str, arguments: Value) -> Value {
        self.call_as(tool, operator(), arguments)
    }

    fn call_as(&self, tool: &str, context: ToolContext, arguments: Value) -> Value {
        self.try_call(tool, context, arguments)
            .unwrap_or_else(|error| panic!("{tool}: {error}"))
    }

    fn finish(&self, reply: &Value) -> Uuid {
        let id = id_of(reply);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.control.is_active(id) {
            assert!(Instant::now() < deadline, "the run did not end");
            self.fx
                .run(async { tokio::time::sleep(Duration::from_millis(5)).await });
        }
        id
    }

    fn exposed(&self) -> Vec<String> {
        self.registry
            .tools(SERVER)
            .map(|tool| tool.name().to_owned())
            .filter(|name| name.starts_with(EXPOSED))
            .collect()
    }

    /// A run of any project. The fixture's own reader sees one project only.
    fn execution(&self, id: Uuid) -> Option<PipelineExecution> {
        self.fx
            .run(self.fx.store_for(None).get_execution(id))
            .expect("read execution")
    }

    /// The part of a run's rows that a recorded snapshot fixes.
    fn rows(&self, id: Uuid) -> Value {
        let execution = self.execution(id).expect("execution row");
        let steps: Vec<_> = self
            .fx
            .steps(id)
            .into_iter()
            .map(|step| {
                json!({
                    "step_id": step.step_id,
                    "status": step.status.as_str(),
                    "error": step.error,
                    "output": step.output_json,
                    "approved_by": step.approved_by,
                    "approved": step.approved_at.is_some(),
                    "token": step.approval_token.is_some(),
                    "completed": step.completed_at.is_some(),
                })
            })
            .collect();
        json!({
            "status": execution.status.as_str(),
            "outputs": execution.outputs_json,
            "completed": execution.completed_at.is_some(),
            "steps": steps,
        })
    }

    fn count(&self) -> i64 {
        self.fx.execution_count()
    }

    fn token(&self, id: Uuid) -> String {
        self.fx.steps(id)[0]
            .approval_token
            .clone()
            .expect("the step waits for approval")
    }
}

/// The projection of [`Rig::rows`] over a recorded snapshot.
fn recorded_rows(snapshot: &Value) -> Value {
    let decoded = |value: &Value| match value.as_str() {
        Some(text) => serde_json::from_str(text).expect("recorded JSON column"),
        None => Value::Null,
    };
    let execution = &snapshot["execution"];
    let steps: Vec<_> = snapshot["steps"]
        .as_array()
        .expect("recorded steps")
        .iter()
        .map(|step| {
            json!({
                "step_id": step["step_id"],
                "status": step["status"],
                "error": step["error"],
                "output": decoded(&step["output_json"]),
                "approved_by": step["approved_by"],
                "approved": !step["approved_at"].is_null(),
                "token": !step["approval_token"].is_null(),
                "completed": !step["completed_at"].is_null(),
            })
        })
        .collect();
    json!({
        "status": execution["status"],
        "outputs": decoded(&execution["outputs_json"]),
        "completed": !execution["completed_at"].is_null(),
        "steps": steps,
    })
}

fn seed(
    fx: &Fixture,
    store: &PipelineStore,
    project_id: Option<Uuid>,
    enabled: bool,
    definition: &Value,
) {
    fx.run(store.create(CreateDefinition {
        project_id,
        name: definition["name"].as_str().expect("name").to_owned(),
        description: definition["description"].as_str().map(str::to_owned),
        enabled,
        version: "1.0".to_owned(),
        definition_json: definition.clone(),
        canvas_json: None,
        source: DefinitionSource::Installed,
        tags: None,
    }))
    .expect("seed definition");
}

fn exposed(name: &str) -> Value {
    json!({
        "name": name,
        "type": "pipeline",
        "expose_as_tool": true,
        "steps": [{"id": "produce", "exec": "synthetic echo"}],
    })
}

fn success() -> Value {
    json!({
        "name": "synthetic-runtime-success",
        "type": "pipeline",
        "inputs": {"label": {"type": "string", "default": "default-label"}},
        "steps": [
            {"id": "produce", "exec": "synthetic echo ${{ inputs.label }}"},
            {
                "id": "skip",
                "exec": "synthetic must-not-execute",
                "condition": "inputs.label == 'never'",
            },
        ],
        "outputs": {"result": "${{ steps.produce.output.stdout }}"},
    })
}

fn gated() -> Value {
    json!({
        "name": "synthetic-runtime-approval",
        "type": "pipeline",
        "steps": [{
            "id": "gate",
            "exec": "synthetic echo approved",
            "approval": {
                "required": true,
                "message": "Synthetic decision",
                "timeout_seconds": 30,
            },
        }],
    })
}

fn operator() -> ToolContext {
    ToolContext {
        session_id: Some(CALLER.to_string()),
        project_id: Some(PROJECT.to_string()),
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.to_string(),
        }),
        ..ToolContext::default()
    }
}

fn agent() -> ToolCaller {
    ToolCaller::Agent {
        session_id: ORIGIN.to_string(),
        user_id: Some(USER.to_string()),
        project_id: PROJECT.to_string(),
        agent_run_id: None,
    }
}

fn id_of(reply: &Value) -> Uuid {
    reply["execution_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .unwrap_or_else(|| panic!("no execution id: {reply}"))
}

/// Replaces generated ids, their eight-character prefixes, timestamps and approval tokens.
fn normal(value: &Value, tokens: &[&str]) -> Value {
    let mut text = value.to_string();
    for (recorded, native) in RECORDED_PROJECTS {
        text = text.replace(&native.to_string(), recorded);
    }
    for token in tokens {
        text = text.replace(token, "<approval>");
    }
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if !rest.is_char_boundary(0) {
            at += 1;
        } else if let Some(id) = rest.get(..36).filter(|id| Uuid::parse_str(id).is_ok()) {
            if id.starts_with("4445") {
                at += 36;
                continue;
            }
            let (id, prefix) = (id.to_owned(), id[..8].to_owned());
            text = text.replace(&id, "<id>").replace(&prefix, "<id>");
        } else if let Some(length) = timestamp(rest) {
            text.replace_range(at..at + length, "<timestamp>");
        } else if let Some(length) = marker(rest) {
            let name = if rest.starts_with("<id-") {
                "<id>"
            } else {
                "<approval>"
            };
            text.replace_range(at..at + length, name);
            at += name.len();
        } else {
            at += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    let mut value: Value = serde_json::from_str(&text).expect("normalized JSON");
    step_rows(&mut value);
    value
}

/// The length of a numbered recording marker such as `<id-3>` at the start of `text`.
fn marker(text: &str) -> Option<usize> {
    if text.starts_with("<id-") || text.starts_with("<approval-") {
        text.find('>').map(|end| end + 1)
    } else {
        None
    }
}

/// The length of an RFC 3339 timestamp at the start of `text`.
fn timestamp(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let shape = b"dddd-dd-ddTdd:dd:dd";
    let fits = bytes.len() > shape.len()
        && shape.iter().zip(bytes).all(|(want, have)| match want {
            b'd' => have.is_ascii_digit(),
            b'T' => matches!(have, b'T' | b' '),
            want => want == have,
        });
    if !fits {
        return None;
    }
    let mut end = shape.len();
    if bytes[end] == b'.' {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
    }
    match bytes.get(end)? {
        b'Z' => Some(end + 1),
        b'+' | b'-' if bytes.len() >= end + 6 => Some(end + 6),
        _ => None,
    }
}

/// Step rows carry a serial id.
fn step_rows(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(step_rows),
        Value::Object(fields) => {
            if fields.contains_key("step_id") && fields.contains_key("id") {
                fields.insert("id".to_owned(), json!("<step-row>"));
            }
            fields.values_mut().for_each(step_rows);
        }
        _ => {}
    }
}

fn assert_recorded(what: &str, native: &Value, recorded: &Value) {
    assert_eq!(normal(native, &[]), normal(recorded, &[]), "{what}");
}

#[test]
fn schemas_and_descriptions_are_pythons() {
    let Some(rig) = Rig::new(&[]) else { return };
    let recorded = tools();
    for (name, tool) in recorded["tools"].as_object().expect("recorded tools") {
        let native = rig.registry.tool(SERVER, name).expect("registered tool");
        let schema = &tool["schema"];
        assert_eq!(native.description(), schema["description"], "{name}");
        assert_eq!(*native.input_schema(), schema["inputSchema"], "{name}");
        assert_eq!(native.read_only(), tool["read_only"] == true, "{name}");
    }
    assert_eq!(recorded["tools"].as_object().unwrap().len(), 13);
    assert_eq!(rig.registry.tools(SERVER).count(), 6 + 13);
}

#[test]
fn a_run_its_status_and_its_step_status_are_replayed() {
    let Some(rig) = Rig::new(&[success()]) else {
        return;
    };
    let recorded = &runtime()["success"];
    let run = rig.call(
        "run_pipeline",
        json!({"name": "synthetic-runtime-success", "inputs": {"label": "synthetic-label"}}),
    );
    assert_recorded("run", &run, &recorded["mcp_run"]);
    let id = rig.finish(&run);
    assert_eq!(rig.rows(id), recorded_rows(&recorded["mcp_database"]));
    let status = rig.call("get_pipeline_status", json!({"execution_id": id}));
    let mut expected = recorded["mcp_status"].clone();
    expected["execution"]["project_id"] = json!(RECORDED_PROJECTS[0].0);
    assert_recorded("status", &status, &expected);
    let steps = rig.call("get_step_status", json!({}));
    assert_recorded("step status", &steps, &recorded["mcp_step_status"]);
    assert_eq!(steps["session_id"], CALLER.to_string());
}

#[test]
fn a_failed_run_is_resumed_as_recorded() {
    let definition = json!({
        "name": "synthetic-runtime-resume",
        "type": "pipeline",
        "steps": [
            {"id": "before", "exec": "synthetic echo before"},
            {"id": "retry", "exec": "synthetic retry"},
            {"id": "after", "exec": "synthetic echo after"},
        ],
    });
    let Some(rig) = Rig::new(&[definition]) else {
        return;
    };
    let run = rig.call("run_pipeline", json!({"name": "synthetic-runtime-resume"}));
    let id = rig.finish(&run);
    assert_eq!(
        rig.fx.execution(id).unwrap().status,
        ExecutionStatus::Failed
    );
    let resumed = rig.call("resume_pipeline", json!({"execution_id": id}));
    assert_recorded("resume", &resumed, &runtime()["resume"]["resume"]);
    assert_eq!(id_of(&resumed), id);
    rig.finish(&resumed);
}

#[test]
fn a_foreign_cancel_changes_nothing_and_an_owner_cancels() {
    let Some(rig) = Rig::new(&[]) else { return };
    let recorded = &runtime()["control"];
    let id = rig
        .fx
        .seed_execution("synthetic-runtime-control", ExecutionStatus::Running);
    rig.fx
        .seed_step(id, "synthetic-current", StepStatus::Running, None, None);
    let before = rig.fx.execution(id).unwrap();
    let arguments = json!({"execution_id": id});

    let failed = rig.call("fail_pipeline", json!({"message": "synthetic guard reply"}));
    assert_recorded("fail", &failed, &recorded["fail_reply"]);

    let foreign = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: ORIGIN.to_string(),
        }),
        ..operator()
    };
    let refused = rig.call_as("cancel_pipeline", foreign, arguments.clone());
    assert_recorded("foreign", &refused, &recorded["foreign_cancel"]);
    assert!(rig.fx.execution(id).unwrap() == before, "the row changed");
    assert_eq!(rig.rows(id), recorded_rows(&recorded["foreign_database"]));

    let cancelled = rig.call("cancel_pipeline", arguments);
    assert_recorded("owner", &cancelled, &recorded["owner_cancel"]);
    assert_eq!(rig.rows(id), recorded_rows(&recorded["owner_database"]));
    assert_eq!(
        *rig.owners.0.lock().unwrap(),
        vec![Some(ORIGIN.to_string()), Some(USER.to_string())]
    );
}

#[test]
fn a_caller_scope_bound_to_no_user_owns_nothing() {
    let Some(rig) = Rig::new(&[]) else { return };
    let id = rig
        .fx
        .seed_execution("synthetic-runtime-control", ExecutionStatus::Running);
    let bound = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::bound(None),
        }),
        ..operator()
    };
    let refused = rig.call_as("cancel_pipeline", bound, json!({"execution_id": id}));
    assert_eq!(refused["error_code"], "machine_not_owned", "{refused}");
    // Work that no caller scope is bound to is the daemon's own, as in Python.
    let unbound = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
        ..operator()
    };
    let cancelled = rig.call_as("cancel_pipeline", unbound, json!({"execution_id": id}));
    assert_eq!(cancelled["success"], true, "{cancelled}");
    assert_eq!(*rig.owners.0.lock().unwrap(), vec![None]);
}

#[test]
fn approvals_and_rejections_are_replayed() {
    let Some(rig) = Rig::new(&[gated()]) else {
        return;
    };
    for decision in ["approve", "reject"] {
        let recorded = &runtime()["approvals"][format!("mcp_{decision}")];
        let run = rig.call(
            "run_pipeline",
            json!({"name": "synthetic-runtime-approval"}),
        );
        let id = rig.finish(&run);
        let token = rig.token(id);
        assert_eq!(
            normal(&rig.rows(id), &[]),
            normal(&recorded_rows(&recorded["waiting_database"]), &[])
        );
        let tool = format!("{decision}_pipeline");
        let decided = rig.call(&tool, json!({"token": token}));
        assert_recorded(&tool, &decided, &recorded["decision"]);
        assert_eq!(id_of(&decided), id);
        let after = rig.rows(id);
        assert_eq!(
            normal(&after, &[]),
            normal(&recorded_rows(&recorded["decided_database"]), &[])
        );
        let reused = rig.call(&tool, json!({"token": token}));
        assert_eq!(
            normal(&reused, &[&token]),
            normal(&recorded["reused_token"], &[])
        );
        assert_eq!(rig.rows(id), after, "a used token changed a row");
    }
}

#[test]
fn the_decider_is_the_verified_caller() {
    let Some(rig) = Rig::new(&[gated()]) else {
        return;
    };
    let decided_by = |context: ToolContext| {
        let run = rig.call(
            "run_pipeline",
            json!({"name": "synthetic-runtime-approval"}),
        );
        let id = rig.finish(&run);
        let reply = rig.call_as("approve_pipeline", context, json!({"token": rig.token(id)}));
        (reply, rig.fx.steps(id)[0].clone())
    };
    // An agent's token names its own session, whatever session the call claims.
    let (_, step) = decided_by(ToolContext {
        caller: Some(agent()),
        ..operator()
    });
    assert_eq!(step.approved_by, Some(format!("session:{ORIGIN}")));
    let (_, step) = decided_by(ToolContext {
        session_id: None,
        ..operator()
    });
    assert_eq!(step.approved_by.as_deref(), Some("operator"));
    let sessionless = ToolContext {
        session_id: None,
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
        ..operator()
    };
    let (refused, step) = decided_by(sessionless);
    assert_eq!(
        refused,
        json!({
            "success": false,
            "error_code": "forbidden",
            "error": "Approval decisions need an authenticated caller",
        })
    );
    assert_eq!(step.status, StepStatus::WaitingApproval);
}

/// Diverges from Python by coordinator ruling 58ef024f: a token past its deadline is refused
/// before the expiry sweep too, where Python still takes it.
#[test]
fn an_expired_token_changes_nothing() {
    let Some(rig) = Rig::new(&[gated()]) else {
        return;
    };
    for (decision, swept) in [
        ("approve_pipeline", true),
        ("reject_pipeline", true),
        ("approve_pipeline", false),
        ("reject_pipeline", false),
    ] {
        let run = rig.call(
            "run_pipeline",
            json!({"name": "synthetic-runtime-approval"}),
        );
        let id = rig.finish(&run);
        let token = rig.token(id);
        rig.fx.sql(&format!(
            "UPDATE step_executions SET started_at = now() - interval '1 hour'
             WHERE execution_id = '{id}'"
        ));
        if swept {
            let step = rig.fx.steps(id)[0].id;
            rig.fx
                .run(rig.fx.store().expire_approval_timeout(step, id))
                .expect("expire the approval");
        }
        let before = rig.rows(id);
        let status = if swept { "failed" } else { "waiting_approval" };
        assert_eq!(before["steps"][0]["status"], status, "{before}");
        let reply = rig.call(decision, json!({"token": token}));
        assert_eq!(
            reply,
            json!({
                "success": false,
                "error": format!("Invalid or already used approval token: {token}"),
            })
        );
        assert_eq!(rig.rows(id), before);
    }
}

#[test]
fn two_approvals_at_once_take_effect_once() {
    let Some(fx) = Fixture::parallel() else {
        return;
    };
    let rig = Rig::over(fx, &[gated()]);
    let run = rig.call(
        "run_pipeline",
        json!({"name": "synthetic-runtime-approval"}),
    );
    let id = rig.finish(&run);
    let token = rig.token(id);
    let calls: Vec<_> = (0..2)
        .map(|_| {
            let (registry, arguments) = (rig.registry.clone(), json!({"token": token}));
            rig.fx.spawn(async move {
                registry
                    .call(SERVER, "approve_pipeline", operator(), arguments)
                    .await
            })
        })
        .collect();
    let replies: Vec<_> = calls
        .into_iter()
        .map(|call| rig.fx.run(call).expect("joined").expect("reply"))
        .collect();
    let won = replies.iter().filter(|reply| reply["success"] == true);
    assert_eq!(won.count(), 1, "{replies:?}");
    // The approved run continues in the background.
    rig.finish(&run);
    assert_eq!(
        rig.fx.execution(id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(rig.fx.steps(id).len(), 1);
}

/// Owns every machine, once `go` has a permit.
struct Held {
    asked: Semaphore,
    go: Semaphore,
}

impl MachineOwner for Held {
    fn require_owned(&self, _machine: Uuid) -> BoxFuture<'_, Result<(), &'static str>> {
        self.asked.add_permits(1);
        Box::pin(async {
            let _go = self.go.acquire().await.expect("open");
            Ok(())
        })
    }
}

/// A cancel that has started decides its run alone: a reject of the same run waits for it.
#[test]
fn a_reject_waits_for_a_cancel_of_the_same_run() {
    let Some(fx) = Fixture::parallel() else {
        return;
    };
    let rig = Rig::over(fx, &[gated()]);
    let run = rig.call(
        "run_pipeline",
        json!({"name": "synthetic-runtime-approval"}),
    );
    let id = rig.finish(&run);
    let arguments = json!({"token": rig.token(id)});
    let held = Arc::new(Held {
        asked: Semaphore::new(0),
        go: Semaphore::new(0),
    });
    let (control, owner) = (rig.control.clone(), held.clone());
    let cancel = rig
        .fx
        .spawn(async move { control.cancel(id, Some(&*owner)).await });
    drop(rig.fx.run(held.asked.acquire()).expect("open"));
    let registry = rig.registry.clone();
    let mut reject = rig.fx.spawn(async move {
        registry
            .call(SERVER, "reject_pipeline", operator(), arguments)
            .await
    });
    let early = rig
        .fx
        .run(async { tokio::time::timeout(Duration::from_millis(500), &mut reject).await });
    assert!(early.is_err(), "the reject did not wait: {early:?}");
    held.go.add_permits(1);
    let cancelled = rig.fx.run(cancel).expect("joined").expect("reply");
    assert_eq!(cancelled["success"], true, "{cancelled}");
    let rejected = rig.fx.run(reject).expect("joined").expect("reply");
    assert_eq!(rejected["success"], false, "{rejected}");
    assert_eq!(
        rig.fx.execution(id).unwrap().status,
        ExecutionStatus::Cancelled
    );
}

/// Python's argument for each tool's target, as the recorder passes it.
fn arguments(tool: &str, target: &str) -> Value {
    match tool {
        "run_pipeline" | "evaluate_pipeline" => json!({"name": target}),
        "resume_pipeline" | "cancel_pipeline" | "get_pipeline_status" => {
            json!({"execution_id": target})
        }
        "fail_pipeline" => json!({"message": target}),
        "approve_pipeline" | "reject_pipeline" => json!({"token": target}),
        "search_pipeline_executions" => json!({"query": target}),
        "clear_pipeline_execution_history" => json!({"pipeline_name": target}),
        "pipeline_eval" => json!({"data": {"value": target}}),
        _ => json!({}),
    }
}

#[test]
fn refusals_are_replayed_and_change_no_row() {
    let Some(rig) = Rig::new(&[]) else { return };
    let recorded = &tools()["refusals"];
    let token = "synthetic-foreign-token";
    let foreign = rig
        .fx
        .seed_run(OTHER_PROJECT, "synthetic-foreign", None, &json!({}));
    let held = rig
        .fx
        .seed_run(OTHER_PROJECT, "synthetic-foreign-held", None, &json!({}));
    rig.fx.wait_at(held, "gate", token);
    let before = (rig.execution(foreign), rig.rows(held));
    assert!(before.0.is_some(), "the foreign run is readable");

    for (tool, cases) in recorded.as_object().expect("recorded refusals") {
        let Some(cases) = cases.as_object().filter(|_| tool != "unknown_session") else {
            continue;
        };
        for (case, expected) in cases {
            let by_token = arguments(tool, "")["token"].is_string();
            let target = match case.as_str() {
                "malformed" => "synthetic-malformed".to_owned(),
                "foreign" if by_token => token.to_owned(),
                "foreign" => foreign.to_string(),
                _ => MISSING.to_owned(),
            };
            let mut arguments = arguments(tool, &target);
            let mut context = operator();
            if matches!(case.as_str(), "no_session" | "neither") {
                // The recorder's calls carry no operator credential, which would decide by itself.
                context.session_id = None;
                context.caller = Some(ToolCaller::DaemonOwned {
                    launcher: LauncherScope::unbound(),
                });
            }
            match case.as_str() {
                "no_project" | "neither" => context.project_id = None,
                "unknown_argument" => arguments["synthetic_unknown"] = json!(1),
                _ => {}
            }
            let what = format!("{tool} {case}");
            let reply = rig.try_call(tool, context, arguments);
            if expected["raised"].is_string() {
                // Python raised. The native tool refuses, in the registry or by a reply.
                let accepted = matches!(&reply, Ok(reply) if reply["success"] != false);
                assert!(!accepted, "{what}: {reply:?}");
            } else {
                let mut reply = reply.unwrap_or_else(|error| panic!("{what}: {error}"));
                let mut expected = expected.clone();
                // Which executions exist is this fixture's own; `queries` compares the pages.
                for page in [&mut reply, &mut expected] {
                    if let Some(page) = page.as_object_mut() {
                        for field in ["executions", "total", "status_summary"] {
                            page.remove(field);
                        }
                    }
                    // The text after the prefix is PostgreSQL's own.
                    let prefix = "Failed to get status: ";
                    if page["error"]
                        .as_str()
                        .is_some_and(|text| text.starts_with(prefix))
                    {
                        page["error"] = json!(prefix);
                    }
                }
                assert_recorded(&what, &reply, &expected);
            }
        }
    }
    let unknown = rig.call(
        "get_step_status",
        json!({"session_id": "synthetic-unknown-session"}),
    );
    assert_recorded("unknown session", &unknown, &recorded["unknown_session"]);
    let after = rig.execution(foreign);
    assert!(after == before.0, "a foreign row changed");
    assert_eq!(rig.rows(held), before.1, "a foreign decision took effect");
    assert_eq!(rig.count(), 2);
}

#[test]
fn a_call_without_a_verified_caller_is_refused() {
    let Some(rig) = Rig::new(&[gated()]) else {
        return;
    };
    let run = rig.call(
        "run_pipeline",
        json!({"name": "synthetic-runtime-approval"}),
    );
    let id = rig.finish(&run);
    let before = rig.rows(id);
    for tool in tools()["tools"].as_object().unwrap().keys() {
        let target = match tool.as_str() {
            "approve_pipeline" | "reject_pipeline" => rig.token(id),
            "run_pipeline" => "synthetic-runtime-approval".to_owned(),
            _ => id.to_string(),
        };
        let nobody = ToolContext {
            caller: None,
            ..operator()
        };
        let reply = rig.call_as(tool, nobody, arguments(tool, &target));
        assert_eq!(reply["success"], false, "{tool}: {reply}");
        let error = reply["error"].as_str().unwrap_or_default();
        assert!(error.contains("verified caller"), "{tool}: {reply}");
    }
    assert_eq!(rig.rows(id), before);
    assert_eq!(rig.count(), 1);
}

#[test]
fn lists_and_searches_are_replayed() {
    let Some(rig) = Rig::new(&[]) else { return };
    let recorded = &tools()["queries"];
    let mut reviewed = None;
    for (index, status) in ["completed", "failed", "running"].into_iter().enumerate() {
        let name = format!("synthetic-query-{index}");
        let id = rig.fx.seed_execution(&name, ExecutionStatus::Pending);
        let failed = status == "failed";
        rig.fx.seed_step(
            id,
            "query-step",
            if failed {
                StepStatus::Failed
            } else {
                StepStatus::Completed
            },
            Some(r#"{"stdout": "synthetic-needle"}"#),
            failed.then_some("synthetic-haystack"),
        );
        let ended = if status == "running" { "NULL" } else { "now()" };
        rig.fx.sql(&format!(
            r#"UPDATE pipeline_executions SET status = '{status}', completed_at = {ended},
                 inputs_json = '{{"count": 7}}', outputs_json = '{{"result": [1, null]}}'
               WHERE id = '{id}'"#
        ));
        if index == 0 {
            rig.fx.sql(&format!(
                r#"UPDATE pipeline_executions SET review_json = '{{"verdict": "synthetic"}}'
                   WHERE id = '{id}'"#
            ));
            reviewed = Some(id);
        }
    }
    let status = rig.call("get_pipeline_status", json!({"execution_id": reviewed}));
    assert_recorded("status", &status, &recorded["status"]);

    // The recorder's list also holds the runs of its earlier sections, so the unfiltered pages
    // are compared on the rows this test seeds.
    let lists = [
        ("status", json!({"status": "failed"})),
        (
            "name",
            json!({"pipeline_name": "synthetic-query-1", "status": "running"}),
        ),
        ("parent", json!({"parent_execution_id": MISSING})),
        ("invalid_status", json!({"status": "synthetic"})),
        ("blank_status", json!({"status": ""})),
        ("zero_limit", json!({"limit": 0})),
        ("negative_offset", json!({"offset": -1})),
    ];
    for (case, arguments) in lists {
        let reply = rig.call("list_pipeline_executions", arguments);
        let mut expected = recorded["list"][case].clone();
        if case == "status" {
            expected["status_summary"] = json!({"completed": 1, "failed": 1, "running": 1});
        }
        assert_recorded(&format!("list {case}"), &reply, &expected);
    }
    let full = rig.call(
        "list_pipeline_executions",
        json!({"brief": false, "include_steps": true}),
    );
    let rows = recorded["list"]["full_with_steps"]["executions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| {
            row["pipeline_name"]
                .as_str()
                .is_some_and(|name| name.starts_with("synthetic-query-"))
        })
        .cloned()
        .collect();
    assert_recorded("full rows", &full["executions"], &Value::Array(rows));
    assert_eq!(
        (&full["total"], &full["limit"], &full["offset"]),
        (&json!(3), &json!(50), &json!(0))
    );

    let searches = [
        ("name", json!({"query": "  synthetic-query  "})),
        ("wildcard", json!({"query": "%"})),
        ("error", json!({"query": "haystack", "include_steps": true})),
        (
            "error_off",
            json!({"query": "haystack", "search_errors": false}),
        ),
        ("output", json!({"query": "needle", "search_outputs": true})),
        ("output_off", json!({"query": "needle"})),
        ("blank", json!({"query": "   "})),
        (
            "invalid_status",
            json!({"query": "synthetic", "status": "synthetic"}),
        ),
        ("zero_limit", json!({"query": "synthetic", "limit": 0})),
        (
            "negative_offset",
            json!({"query": "synthetic", "offset": -1}),
        ),
    ];
    for (case, arguments) in searches {
        let reply = rig.call("search_pipeline_executions", arguments);
        assert_recorded(&format!("search {case}"), &reply, &recorded["search"][case]);
    }
}

#[test]
fn clearing_history_touches_only_pythons_rows() {
    let Some(rig) = Rig::new(&[]) else { return };
    let recorded = &tools()["history"];
    let tool = "clear_pipeline_execution_history";
    let name = "synthetic-history";
    let root = rig.fx.seed_execution(name, ExecutionStatus::Completed);
    let child = rig
        .fx
        .seed_execution("synthetic-history-child", ExecutionStatus::Running);
    rig.fx.sql(&format!(
        "UPDATE pipeline_executions SET parent_execution_id = '{root}' WHERE id = '{child}'"
    ));
    let kept = rig
        .fx
        .seed_execution("synthetic-history-kept", ExecutionStatus::Completed);
    let other = rig.fx.seed_run(OTHER_PROJECT, name, None, &json!({}));
    rig.fx.sql(&format!(
        "UPDATE pipeline_executions SET status = 'completed' WHERE id = '{other}'"
    ));
    let remaining = || {
        let mut rows: Vec<_> = [root, child, kept, other]
            .into_iter()
            .filter_map(|id| rig.execution(id))
            .map(|row| json!([row.project_id, row.pipeline_name]))
            .collect();
        rows.sort_by_key(ToString::to_string);
        Value::Array(rows)
    };
    let confirmed = json!({"pipeline_name": name, "confirm": true});

    let preview = rig.call(tool, json!({"pipeline_name": name}));
    assert_recorded("preview", &preview, &recorded["blocked_preview"]);
    let blocked = rig.call(tool, confirmed.clone());
    assert_recorded("blocked", &blocked, &recorded["blocked"]);
    assert_recorded("kept", &remaining(), &recorded["after_blocked"]);
    rig.fx.sql(&format!(
        "UPDATE pipeline_executions SET status = 'completed' WHERE id = '{child}'"
    ));
    let cleared = rig.call(tool, confirmed.clone());
    assert_recorded("cleared", &cleared, &recorded["cleared"]);
    let left = remaining();
    assert_recorded("left", &left, &recorded["after_cleared"]);
    assert_eq!(left[1], json!([OTHER_PROJECT, name]));
    let again = rig.call(tool, confirmed);
    assert_recorded("nothing left", &again, &recorded["nothing_left"]);
}

#[test]
fn definitions_are_evaluated_as_recorded() {
    let Some(rig) = Rig::new(&[success()]) else {
        return;
    };
    rig.fx.sql(
        r#"INSERT INTO pipeline_definitions (id, name, enabled, version, definition_json, source)
           VALUES (gen_random_uuid(), 'synthetic-runtime-invalid', true, '1.0',
             '{"name": "synthetic-runtime-invalid", "steps": [{"id": "invalid"}]}', 'installed')"#,
    );
    let recorded = &runtime()["evaluation"];
    let valid = rig.call(
        "evaluate_pipeline",
        json!({"name": "synthetic-runtime-success"}),
    );
    assert_recorded("valid", &valid, &recorded["evaluate_valid"]);
    // The text after the pipeline's name is the validator's own, pydantic's in Python.
    let mut invalid = rig.call(
        "evaluate_pipeline",
        json!({"name": "synthetic-runtime-invalid"}),
    );
    let mut expected = recorded["evaluate_invalid"].clone();
    let prefix = "Failed to load pipeline 'synthetic-runtime-invalid': ";
    for reply in [&mut invalid, &mut expected] {
        let message = &mut reply["items"][0]["message"];
        let text = message.as_str().unwrap_or_default();
        assert!(text.starts_with(prefix), "{text}");
        *message = json!(prefix);
    }
    assert_recorded("invalid", &invalid, &expected);
}

#[test]
fn text_values_are_coerced_as_python_does() {
    let Some(rig) = Rig::new(&[]) else { return };
    let recorded = tools();
    let cases = recorded["coercion"].as_array().expect("coercion cases");
    let data: Map<String, Value> = cases
        .iter()
        .map(|case| &case["input"])
        .map(|input| (input.as_str().unwrap().to_owned(), input.clone()))
        .collect();
    let reply = rig.call("pipeline_eval", json!({"data": data}));
    for case in cases {
        let input = case["input"].as_str().unwrap();
        let value = &reply[input];
        let text = case["value"].as_str().unwrap();
        let digits = value.to_string();
        let matches = match case["type"].as_str().unwrap() {
            "bool" => value.as_bool() == Some(text == "True"),
            // As in the renderer, an integer past 64 bits stays text: a JSON number would lose digits.
            "int" if text.parse::<i64>().is_err() && text.parse::<u64>().is_err() => value == input,
            "int" => value.is_number() && digits == text,
            // JSON has no infinity and no NaN: the text stays as it came.
            "float" if text.ends_with("inf") || text == "nan" => value == input,
            "float" => value.is_f64() && value.as_f64() == text.parse().ok(),
            _ => value == input,
        };
        assert!(matches, "{input:?}: {value} is not Python's {text}");
    }
    let recorded = &runtime()["evaluation"]["pipeline_eval"];
    let reply = rig.call(
        "pipeline_eval",
        json!({"data": {"count": "7", "allow": "false", "label": "synthetic"}}),
    );
    assert_eq!(reply, *recorded);
    let kept = json!({"nested": {"count": "7"}, "none": null, "list": ["true"]});
    assert_eq!(rig.call("pipeline_eval", json!({"data": kept})), kept);
}

/// Differs from Python by security review: PostgreSQL's own text never reaches the caller.
#[test]
fn a_malformed_execution_id_gets_a_fixed_text() {
    let Some(rig) = Rig::new(&[]) else { return };
    for (tool, text) in [
        (
            "get_pipeline_status",
            "Failed to get status: invalid execution id",
        ),
        ("cancel_pipeline", "Invalid execution id"),
        ("resume_pipeline", "Invalid execution id"),
    ] {
        let reply = rig.call(tool, json!({"execution_id": "synthetic-malformed"}));
        assert_eq!(reply, json!({"success": false, "error": text}), "{tool}");
    }
}

/// Python shows another project's session and its variables. Approved as a security difference:
/// such a session answers like one that does not exist.
#[test]
fn another_projects_session_answers_like_an_unknown_one() {
    let Some(rig) = Rig::new(&[]) else { return };
    let foreign = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0031);
    rig.fx.sql(&format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
         VALUES ('{foreign}', 'synthetic-foreign', '{MACHINE}', 'codex', '{OTHER_PROJECT}')"
    ));
    let run = rig
        .fx
        .seed_run(OTHER_PROJECT, "synthetic-foreign", None, &json!({}));
    rig.fx.sql(&format!(
        "UPDATE pipeline_executions SET session_id = '{foreign}' WHERE id = '{run}'"
    ));

    let own = rig.call("get_step_status", json!({"session_id": CALLER}));
    assert_eq!(own["success"], true, "{own}");
    let missing = Uuid::parse_str(MISSING).unwrap();
    let [seen, unknown] = [foreign, missing].map(|session| {
        let reply = rig.call("get_step_status", json!({"session_id": session}));
        assert_eq!(reply["success"], false, "{reply}");
        reply.to_string().replace(&session.to_string(), "<session>")
    });
    assert_eq!(seen, unknown);

    for brief in [true, false] {
        let listed = rig.call(
            "list_pipeline_executions",
            json!({"session_id": foreign, "brief": brief, "include_steps": true}),
        );
        assert_eq!(listed["success"], true, "{listed}");
        assert_eq!(listed["executions"], json!([]));
        assert_eq!(listed["total"], 0);
        assert!(!listed.to_string().contains(&run.to_string()), "{listed}");
    }
}

/// The tool refuses another project's token even when the executor could decide it.
#[test]
fn a_decision_needs_the_tokens_own_project() {
    let Some(fx) = Fixture::new() else { return };
    let rig = Rig::deciding_for(OTHER_PROJECT, fx, &[]);
    for tool in ["approve_pipeline", "reject_pipeline"] {
        let token = format!("synthetic-held-{tool}");
        let run = rig
            .fx
            .seed_run(OTHER_PROJECT, "synthetic-held", None, &json!({}));
        // An approval continues the run under the scope it was launched with.
        rig.fx.sql(&format!(
            "UPDATE pipeline_executions SET launch_scope = jsonb_build_object(\
             'project_id', '{OTHER_PROJECT}'::uuid, 'machine_id', '{MACHINE}'::uuid, \
             'session_id', NULL, 'kind', 'no_request') WHERE id = '{run}'"
        ));
        rig.fx.wait_at(run, "gate", &token);
        let before = rig.rows(run);

        let refused = rig.call(tool, json!({"token": token}));
        assert_eq!(
            refused,
            json!({
                "success": false,
                "error": format!("Invalid or already used approval token: {token}"),
            }),
            "{tool}"
        );
        assert_eq!(rig.rows(run), before, "{tool}");

        let owner = ToolContext {
            project_id: Some(OTHER_PROJECT.to_string()),
            ..operator()
        };
        rig.call_as(tool, owner, json!({"token": token}));
        assert_ne!(rig.rows(run), before, "{tool}: the token was usable");
    }
}

/// Python shows the installed steps and variable defaults while the instance is enabled, and the
/// snapshot it started with afterwards.
#[test]
fn step_status_shows_the_agents_current_steps() {
    let Some(rig) = Rig::new(&[]) else { return };
    rig.fx.sql(&format!(
        r#"INSERT INTO agent_step_instances
             (id, session_id, agent_name, current_step, variables, snapshot_json)
           VALUES (gen_random_uuid(), '{CALLER}', 'synthetic-seat', 'wait', '{{"kept": 7}}',
             '{{"steps": [{{"name": "wait"}}], "exit_condition": "synthetic-old"}}');
           INSERT INTO agent_definitions (id, name, definition_json)
           VALUES (gen_random_uuid(), 'synthetic-seat',
             '{{"prompts": {{"agent": "synthetic"}}, "workflows": {{"rule_selectors": {{}}}}}}');
           INSERT INTO agent_step_workflows
             (id, agent_definition_id, steps_json, variables_json, exit_condition)
           SELECT gen_random_uuid(), id, '[{{"name": "wait"}}, {{"name": "finish"}}]',
             '{{"kept": 1, "added": 2}}', 'synthetic-done'
           FROM agent_definitions WHERE name = 'synthetic-seat'"#
    ));
    let mut expected = json!({
        "success": true,
        "has_workflow": true,
        "session_id": CALLER,
        "agent_name": "synthetic-seat",
        "current_step": "wait",
        "steps": ["wait", "finish"],
        "exit_condition": "synthetic-done",
        "variables": {"kept": 7, "added": 2},
        "session_variables": {},
    });
    assert_eq!(rig.call("get_step_status", json!({})), expected);

    rig.fx
        .sql("UPDATE agent_step_instances SET enabled = false");
    expected["steps"] = json!(["wait"]);
    expected["exit_condition"] = json!("synthetic-old");
    expected["variables"] = json!({"kept": 7});
    assert_eq!(rig.call("get_step_status", json!({})), expected);
}

#[test]
fn a_run_belongs_to_the_calling_session() {
    let Some(rig) = Rig::new(&[success(), exposed("synthetic-owned")]) else {
        return;
    };
    // Python's tool has no such parameters and refuses them.
    let claimed = json!({"name": "synthetic-runtime-success", "session_id": ORIGIN,
                         "project_id": OTHER_PROJECT});
    let refused = rig.try_call("run_pipeline", operator(), claimed);
    assert!(
        matches!(refused, Err(ToolError::InvalidArguments(_))),
        "{refused:?}"
    );
    assert_eq!(rig.count(), 0);
    let recorded = tools()["sessions"].take();
    for (tool, recorded_as, arguments) in [
        (
            "run_pipeline",
            "run_pipeline",
            json!({"name": "synthetic-runtime-success"}),
        ),
        (
            "pipeline:synthetic-owned",
            "pipeline:synthetic-exposed-plain",
            json!({"session_id": ORIGIN, "project_id": OTHER_PROJECT}),
        ),
    ] {
        let run = rig.call(tool, arguments);
        let id = rig.finish(&run);
        let row = rig.execution(id).expect("run");
        // The run is recorded under its own child session, registered below the caller.
        assert_eq!(row.session_id, Some(CHILD), "{tool}");
        let child = rig.sessions.registered().pop().expect("child session");
        let filed = json!({
            "source": child.source,
            "external_id": child.external_id.replace(&id.to_string(), "<execution>"),
            "parent_is_caller": child.parent_session_id == CALLER,
            "run_in_callers_project": row.project_id == PROJECT,
            "session_in_callers_project": child.project_id == PROJECT,
        });
        assert_eq!(filed, recorded[recorded_as], "{tool}");
    }
    assert_eq!(rig.sessions.registered().len(), 2);
}

#[test]
fn no_reply_contains_an_approval_token() {
    let Some(rig) = Rig::new(&[gated()]) else {
        return;
    };
    let run = rig.call(
        "run_pipeline",
        json!({"name": "synthetic-runtime-approval"}),
    );
    let id = rig.finish(&run);
    let token = rig.token(id);
    for (tool, arguments) in [
        ("get_pipeline_status", json!({"execution_id": id})),
        ("list_pipeline_executions", json!({})),
        (
            "list_pipeline_executions",
            json!({"brief": false, "include_steps": true}),
        ),
        (
            "search_pipeline_executions",
            json!({"query": "synthetic-runtime-approval", "include_steps": true,
                   "search_outputs": true}),
        ),
    ] {
        let reply = rig.call(tool, arguments).to_string();
        assert!(reply.contains(&id.to_string()), "{tool} shows the run");
        assert!(!reply.contains(&token), "{tool} shows the token");
    }
}

/// The recorder's exposed definitions.
fn with_exposed() -> Option<Rig> {
    let mut inputs = exposed("synthetic-exposed-inputs");
    inputs["description"] = json!("Synthetic exposed pipeline");
    inputs["inputs"] = json!({
        "needed": {"type": "integer", "description": "Synthetic needed input"},
        "typed": {"type": "boolean", "default": false},
        "untyped": {"description": "Synthetic untyped input"},
        "null_default": {"default": null},
        "bare": "synthetic-bare",
        "number": 7,
    });
    let mut hidden = exposed("synthetic-not-exposed");
    hidden["expose_as_tool"] = json!(false);
    let mut change = exposed("synthetic-exposed-change");
    change["inputs"] = json!({"before": {"type": "integer"}});
    let mut untyped = exposed("synthetic-exposed-untyped");
    untyped["inputs"] = json!({"odd": {"type": "synthetic"}, "count": {"type": "integer"}});
    let mut rig = Rig::new(&[
        inputs,
        exposed("synthetic exposed/odd"),
        change,
        untyped,
        exposed("synthetic-exposed-plain"),
        exposed("synthetic-exposed-disable"),
        exposed("synthetic-exposed-rename"),
        hidden,
    ])?;
    for (name, project, enabled) in [
        ("synthetic-exposed-off", None, false),
        ("synthetic-exposed-project", Some(PROJECT), true),
        ("synthetic-exposed-other", Some(OTHER_PROJECT), true),
    ] {
        seed(&rig.fx, &rig.definitions, project, enabled, &exposed(name));
    }
    for (project, description) in [
        (Some(PROJECT), "Synthetic project"),
        (None, "Synthetic global"),
    ] {
        let mut twice = exposed("synthetic-exposed-twice");
        twice["description"] = json!(description);
        seed(&rig.fx, &rig.definitions, project, true, &twice);
    }
    rig.start();
    Some(rig)
}

fn names(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("recorded names")
        .iter()
        .map(|name| name.as_str().expect("name").to_owned())
        .collect()
}

#[test]
fn exposed_pipelines_are_listed_with_pythons_schemas() {
    let Some(rig) = with_exposed() else { return };
    let recorded = tools();
    let at_start = recorded["exposed"]["at_start"].as_array().unwrap();
    let expected: Vec<_> = at_start
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(rig.exposed(), expected);
    for tool in at_start {
        let name = tool["name"].as_str().unwrap();
        let native = rig.registry.tool(SERVER, name).unwrap();
        assert_eq!(native.description(), tool["description"], "{name}");
        assert_eq!(*native.input_schema(), tool["inputSchema"], "{name}");
        assert!(!native.read_only(), "{name}");
    }
}

#[test]
fn an_exposed_pipeline_runs_with_the_callers_context() {
    let Some(rig) = with_exposed() else { return };
    let recorded = &tools()["exposed"];
    let tool = "pipeline:synthetic-exposed-inputs";
    let run = rig.call(
        tool,
        json!({
            "needed": 7,
            "untyped": "synthetic",
            "session_id": MISSING,
            "continuation_prompt": "Synthetic continuation",
            "unlisted": "synthetic",
        }),
    );
    assert_recorded("run", &run, &recorded["run"]);
    let row = rig.fx.execution(rig.finish(&run)).unwrap();
    assert_eq!(
        row.continuation_prompt.as_deref(),
        Some("Synthetic continuation")
    );
    let inputs = row.inputs_json.expect("inputs");
    assert_eq!(
        inputs,
        json!({"needed": 7, "untyped": "synthetic", "unlisted": "synthetic"})
    );
    assert_eq!(row.project_id, PROJECT);

    for (case, context) in [
        (
            "no_session",
            ToolContext {
                session_id: None,
                ..operator()
            },
        ),
        (
            "no_project",
            ToolContext {
                project_id: None,
                ..operator()
            },
        ),
    ] {
        let reply = rig.call_as(tool, context, json!({"needed": 7, "untyped": "synthetic"}));
        assert_recorded(case, &reply, &recorded[case]);
    }
    let foreign = rig.call("pipeline:synthetic-exposed-other", json!({}));
    assert_recorded("foreign project", &foreign, &recorded["foreign_project"]);
    assert_eq!(rig.count(), 1);
}

#[test]
fn a_definition_changed_after_the_start_changes_the_call_and_not_the_list() {
    let Some(mut rig) = with_exposed() else {
        return;
    };
    let recorded = &tools()["exposed"];
    rig.fx.sql(
        r#"UPDATE pipeline_definitions SET enabled = NOT enabled
             WHERE name IN ('synthetic-exposed-disable', 'synthetic-exposed-off');
           UPDATE pipeline_definitions SET name = 'synthetic-exposed-renamed',
             definition_json = jsonb_set(definition_json::jsonb, '{name}',
               '"synthetic-exposed-renamed"')
             WHERE name = 'synthetic-exposed-rename';
           UPDATE pipeline_definitions SET
             definition_json = jsonb_set(definition_json::jsonb, '{inputs}',
               '{"after": {"type": "integer"}}')
             WHERE name = 'synthetic-exposed-change'"#,
    );
    assert_eq!(rig.exposed(), names(&recorded["after_changes"]));
    for (case, name) in [
        ("disabled_call", "synthetic-exposed-disable"),
        ("renamed_call", "synthetic-exposed-rename"),
    ] {
        let reply = rig.call(&format!("{EXPOSED}{name}"), json!({}));
        assert_recorded(case, &reply, &recorded[case]);
    }
    for (case, name) in [
        ("new_name_call", "synthetic-exposed-renamed"),
        ("enabled_call", "synthetic-exposed-off"),
    ] {
        assert!(recorded[case]["raised"].is_string(), "{case}");
        let reply = rig.try_call(&format!("{EXPOSED}{name}"), operator(), json!({}));
        assert!(
            matches!(reply, Err(ToolError::UnknownTool { .. })),
            "{case}: {reply:?}"
        );
    }
    assert_eq!(rig.count(), 0);

    // The listed inputs stay those of the start, and the run takes the current definition.
    let tool = "pipeline:synthetic-exposed-change";
    let listed = rig.registry.tool(SERVER, tool).unwrap().input_schema();
    assert_eq!(*listed, recorded["changed_schema"]["inputSchema"]);
    let routes = &tools()["routes"];
    assert_eq!(routes["changed_new_input"]["mcp"]["is_error"], true);
    let refused = rig.try_call(tool, operator(), json!({"after": 7}));
    assert!(
        matches!(refused, Err(ToolError::InvalidArguments(_))),
        "{refused:?}"
    );
    assert_eq!(rig.count(), 0);
    let run = rig.call(tool, json!({"before": 7}));
    assert_recorded("old input", &run, &recorded["changed_old_input"]);
    let row = rig.execution(rig.finish(&run)).unwrap();
    assert_eq!(row.status, ExecutionStatus::Completed);
    assert_eq!(row.inputs_json, Some(json!({"before": 7})));

    rig.start();
    assert_eq!(rig.exposed(), names(&recorded["next_start"]));
}

/// Python's MCP and REST routes refuse a text for a number or a boolean; only its WebSocket route
/// converts it. The gateway refuses with Python's text, and the registry refuses by itself.
#[test]
fn a_text_argument_is_refused_and_not_converted() {
    let Some(rig) = with_exposed() else { return };
    let recorded = tools();
    for case in ["text_integer", "text_boolean", "exposed_text_integer"] {
        let row = &recorded["routes"][case];
        assert_eq!(row["mcp"]["is_error"], true, "{case}");
        for route in ["rest_call", "rest_path"] {
            assert_eq!(row[route]["error_code"], "INVALID_ARGUMENTS", "{case}");
        }
        let tool = row["tool"].as_str().unwrap();
        let reply = rig.try_call(tool, operator(), row["arguments"].clone());
        assert!(
            matches!(reply, Err(ToolError::InvalidArguments(_))),
            "{case}: {reply:?}"
        );
    }
    let row = &recorded["routes"]["integer"];
    let page = rig.call(row["tool"].as_str().unwrap(), row["arguments"].clone());
    assert_eq!(page["limit"], row["mcp"]["limit"]);
    assert_eq!(rig.count(), 0);
}

#[test]
fn a_name_with_a_space_and_a_slash_is_callable() {
    let Some(rig) = with_exposed() else { return };
    let recorded = &tools()["routes"]["odd_name"];
    let tool = recorded["tool"].as_str().unwrap();
    let run = rig.call(tool, json!({}));
    assert_eq!(run["status"], recorded["mcp"]["status"], "{run}");
    let row = rig.execution(rig.finish(&run)).unwrap();
    assert_eq!(format!("{EXPOSED}{}", row.pipeline_name), tool);
    // Only the exact name finds it.
    for other in ["pipeline:synthetic", "pipeline:synthetic exposed", "odd"] {
        let reply = rig.try_call(other, operator(), json!({}));
        assert!(
            matches!(reply, Err(ToolError::UnknownTool { .. })),
            "{other}: {reply:?}"
        );
    }
    assert_eq!(rig.count(), 1);
}

/// An input type that JSON Schema does not know is not enforced; the inputs beside it are.
#[test]
fn an_unknown_input_type_leaves_the_other_inputs_checked() {
    let Some(rig) = with_exposed() else { return };
    let recorded = &tools()["routes"];
    let tool = recorded["unknown_type"]["tool"].as_str().unwrap();
    for (case, named) in [
        ("beside_unknown_type", "count"),
        ("missing_beside_unknown_type", "count"),
    ] {
        assert_eq!(recorded[case]["mcp"]["is_error"], true, "{case}");
        let reply = rig.try_call(tool, operator(), recorded[case]["arguments"].clone());
        assert!(
            matches!(&reply, Err(ToolError::InvalidArguments(text)) if text.contains(named)),
            "{case}: {reply:?}"
        );
    }
    assert_eq!(rig.count(), 0);
    let row = &recorded["unknown_type"];
    let run = rig.call(tool, row["arguments"].clone());
    assert_eq!(run["status"], row["mcp"]["status"], "{run}");
    let stored = rig.execution(rig.finish(&run)).unwrap().inputs_json;
    assert_eq!(stored.as_ref(), Some(&row["arguments"]));
}

/// The MCP specification's bound on a tool name, in characters:
/// <https://modelcontextprotocol.io/specification/2025-11-25/server/tools#tool-names>
const MAX_TOOL_NAME: usize = 128;

/// Pipeline names no tool can have, each with the reason its log line states.
fn names_left_out() -> [(String, &'static str); 5] {
    let one_too_long = "x".repeat(MAX_TOOL_NAME - EXPOSED.len() + 1);
    [
        ("synthetic\u{1b}escape".to_owned(), "control character"),
        ("synthetic\nline".to_owned(), "control character"),
        ("synthetic\u{85}next".to_owned(), "control character"),
        (one_too_long, "128 characters"),
        ("synthetic-long-".repeat(400), "128 characters"),
    ]
}

fn with_names_left_out(others: &[&str]) -> Option<Rig> {
    let definitions: Vec<_> = names_left_out()
        .iter()
        .map(|(name, _)| exposed(name))
        .chain(others.iter().map(|name| exposed(name)))
        .collect();
    Rig::new(&definitions)
}

/// Such a name is left out by ruling, where Python lists it. Every other tool stays.
#[test]
fn a_pipeline_whose_name_no_tool_can_have_hides_no_other() {
    // The bound counts characters, not bytes.
    let longest = "é".repeat(MAX_TOOL_NAME - EXPOSED.len());
    let Some(rig) = with_names_left_out(&["synthetic-usable", &longest]) else {
        return;
    };
    let mut listed = rig.exposed();
    listed.sort();
    assert_eq!(
        listed,
        ["synthetic-usable", &longest].map(|name| format!("{EXPOSED}{name}"))
    );
    assert_eq!(rig.registry.tools(SERVER).count(), 6 + 13 + 2);
}

/// Only the tool of its own is missing: the definition is listed and runs as any other.
#[test]
fn a_pipeline_left_out_of_the_tools_is_still_listed_and_run() {
    let Some(rig) = with_names_left_out(&[]) else {
        return;
    };
    let listed = rig.call("list_pipelines", json!({}));
    let listed: Vec<_> = listed["pipelines"]
        .as_array()
        .expect("pipelines")
        .iter()
        .map(|pipeline| pipeline["name"].as_str().expect("name"))
        .collect();
    for (name, _) in names_left_out() {
        assert!(listed.contains(&name.as_str()), "{name:?}");
        let run = rig.call("run_pipeline", json!({"name": name}));
        let row = rig.execution(rig.finish(&run)).expect("run");
        assert_eq!(row.pipeline_name, name);
        assert_eq!(row.status, ExecutionStatus::Completed, "{name:?}");
    }
}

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

/// One warning per definition and list build, with a bounded and escaped name.
#[test]
fn a_pipeline_left_out_of_the_tools_is_logged_once_per_build() {
    let Some(mut rig) = with_names_left_out(&["synthetic-usable"]) else {
        return;
    };
    let rows = rig
        .fx
        .run(rig.definitions.list(ListDefinitions::default()))
        .expect("definitions");
    let logs = Logs::default();
    let writer = logs.clone();
    // Only the workspace's own lines: the database driver's lines carry bound parameters.
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish()
        .with(filter_fn(|line| line.target().starts_with("gobby")));
    // A second live dispatcher makes every callsite cache rebuild ask this capture too.
    let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        rig.start();
    }
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).expect("UTF-8 logs");
    let lines: Vec<_> = logs.split_terminator('\n').collect();
    assert_eq!(lines.len(), names_left_out().len(), "{logs}");
    for (name, reason) in names_left_out() {
        let row = rows.iter().find(|row| row.name == name).expect("row");
        let id = row.id.to_string();
        let of_row: Vec<_> = lines.iter().filter(|line| line.contains(&id)).collect();
        assert_eq!(of_row.len(), 1, "{name:?}: {logs}");
        let line = of_row[0];
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains(reason), "{line}");
        assert!(!line.contains(char::is_control), "{line:?}");
        assert!(!line.contains(&name), "{line:?}");
        assert!(line.chars().count() < 400, "{line}");
        let start: String = name.chars().take(12).collect();
        assert!(line.contains(&start.escape_debug().to_string()), "{line}");
    }
}
/// Drop the MCP request while its admitted database operation is blocked on an
/// isolated fixture lock. The database confirms the boundary before the drop.
fn disconnect_blocked_mcp(rig: &Rig, tool: &'static str, arguments: Value, lock: &str) {
    rig.fx.sql(lock);
    let registry = rig.registry.clone();
    let request = rig
        .fx
        .spawn(async move { registry.call(SERVER, tool, operator(), arguments).await });
    let deadline = Instant::now() + Duration::from_secs(5);
    let blocked = loop {
        let blocked: bool = rig
            .fx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
               WHERE datname = current_database()
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                &[],
            )
            .get(0);
        if blocked || request.is_finished() || Instant::now() >= deadline {
            break blocked;
        }
        rig.fx
            .run(async { tokio::time::sleep(Duration::from_millis(5)).await });
    };
    request.abort();
    let response = rig.fx.run(request);
    rig.fx.sql("ROLLBACK");
    assert!(blocked, "{tool} did not reach the held database lock");
    assert!(
        response
            .expect_err("client request was dropped")
            .is_cancelled()
    );
}

fn assert_mcp_effect_persists(rig: &Rig, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "the admitted operation did not persist after disconnect"
        );
        rig.fx
            .run(async { tokio::time::sleep(Duration::from_millis(5)).await });
    }
}

#[test]
fn mcp_run_continues_after_request_disconnect() {
    let Some(rig) = Rig::new(&[success()]) else {
        return;
    };
    disconnect_blocked_mcp(
        &rig,
        "run_pipeline",
        json!({"name": "synthetic-runtime-success", "inputs": {"label": "synthetic-label"}}),
        "BEGIN; LOCK TABLE pipeline_executions IN SHARE MODE",
    );
    let store = rig.fx.store();
    assert_mcp_effect_persists(&rig, || {
        let rows = rig
            .fx
            .run(store.list_executions(Some(ExecutionStatus::Completed), Default::default(), 10, 0))
            .expect("read completed pipeline runs");
        let Some(row) = rows.first() else {
            return false;
        };
        assert_eq!(row.outputs_json, Some(json!({"result": "synthetic-label"})));
        true
    });
}

#[test]
fn mcp_resume_continues_after_request_disconnect() {
    let Some(rig) = Rig::new(&[success()]) else {
        return;
    };
    let back = rig.call(
        "run_pipeline",
        json!({
            "name": "synthetic-runtime-success", "inputs": {"label": "synthetic-label"},
        }),
    );
    let id = rig.finish(&back);
    assert_eq!(
        rig.fx.execution(id).unwrap().status,
        ExecutionStatus::Completed
    );
    rig.fx.sql(&format!(
        "UPDATE pipeline_executions SET status = 'failed', completed_at = NULL
                        WHERE id = '{id}';
                        UPDATE step_executions SET status = 'failed'
                        WHERE execution_id = '{id}' AND step_id = 'produce'"
    ));
    disconnect_blocked_mcp(
        &rig,
        "resume_pipeline",
        json!({"execution_id": id}),
        &format!("BEGIN; SELECT id FROM pipeline_executions WHERE id = '{id}' FOR UPDATE"),
    );
    assert_mcp_effect_persists(&rig, || {
        rig.fx
            .query_one(
                "SELECT status FROM pipeline_executions WHERE id = $1",
                &[&id],
            )
            .get::<_, String>(0)
            == "completed"
    });
    assert_eq!(
        rig.fx.execution(id).unwrap().outputs_json,
        Some(json!({"result": "synthetic-label"}))
    );
}

#[test]
fn mcp_approval_continues_after_request_disconnect() {
    let Some(rig) = Rig::new(&[gated()]) else {
        return;
    };
    let run = rig.call(
        "run_pipeline",
        json!({"name": "synthetic-runtime-approval"}),
    );
    let id = rig.finish(&run);
    disconnect_blocked_mcp(
        &rig,
        "approve_pipeline",
        json!({"token": rig.token(id)}),
        &format!("BEGIN; SELECT id FROM step_executions WHERE execution_id = '{id}' FOR UPDATE"),
    );
    assert_mcp_effect_persists(&rig, || {
        rig.fx
            .query_one(
                "SELECT status FROM pipeline_executions WHERE id = $1",
                &[&id],
            )
            .get::<_, String>(0)
            == "completed"
    });
    let step = &rig.fx.steps(id)[0];
    assert!(step.approval_token.is_none());
    assert_eq!(
        step.approved_by.as_deref(),
        Some(format!("session:{CALLER}").as_str())
    );
}

#[test]
fn mcp_cancel_continues_after_request_disconnect() {
    let Some(rig) = Rig::new(&[gated()]) else {
        return;
    };
    let run = rig.call(
        "run_pipeline",
        json!({"name": "synthetic-runtime-approval"}),
    );
    let id = rig.finish(&run);
    disconnect_blocked_mcp(
        &rig,
        "cancel_pipeline",
        json!({"execution_id": id}),
        &format!("BEGIN; SELECT id FROM pipeline_executions WHERE id = '{id}' FOR UPDATE"),
    );
    assert_mcp_effect_persists(&rig, || {
        rig.fx
            .query_one(
                "SELECT status FROM pipeline_executions WHERE id = $1",
                &[&id],
            )
            .get::<_, String>(0)
            == "cancelled"
    });
    assert!(
        rig.fx
            .execution(id)
            .expect("persisted cancelled execution")
            .completed_at
            .is_some()
    );
}
