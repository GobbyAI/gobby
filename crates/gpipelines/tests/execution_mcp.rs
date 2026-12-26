//! The execution tools and the exposed pipelines, replayed against Python's recordings
//! `runtime.json` and `tools.json` of `tests/contracts/pipeline_execution`.
//!
//! A recorded reply is compared whole. Generated ids and timestamps become markers on both sides.

mod executor_support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_pipelines::executions::{ExecutionStatus, PipelineExecution, StepStatus};
use gobby_pipelines::executor::{BoxFuture, PipelineLoader};
use gobby_pipelines::mcp::PipelineDefinitionTools;
use gobby_pipelines::mcp::executions::{ExecutionToolPorts, MachineOwners, PipelineExecutionTools};
use gobby_pipelines::resolve::{discover, resolve};
use gobby_pipelines::runs::{ChildRun, MachineOwner, RunControl, RunHost, RunPorts};
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, ListDefinitions, PipelineStore};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use executor_support::{
    CALLER, Delivery, Fixture, Log, MACHINE, ORIGIN, PROJECT, Runner, Sessions, USER, exit,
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
        let executor = fx
            .executor(runner, Arc::new(fx.manager()))
            .with_loader(loader.clone())
            .with_sessions(sessions.clone())
            .with_delivery(delivery.clone());
        let control = Arc::new(RunControl::new(
            fx.pool(),
            RunPorts {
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
                control: self.control.clone(),
                sessions: self.sessions.clone(),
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
    assert_eq!(
        rig.fx.execution(id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(rig.fx.steps(id).len(), 1);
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

/// The recorder's exposed definitions, without the one whose name no native tool can have.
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
    let mut rig = Rig::new(&[
        inputs,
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
    rig.start();
    Some(rig)
}

/// Recorded tool names a native registry can hold.
fn usable(names: impl Iterator<Item = String>) -> Vec<String> {
    names
        .filter(|name| !name.contains(|c: char| c.is_whitespace() || c == '/'))
        .collect()
}

fn names(value: &Value) -> Vec<String> {
    usable(
        value
            .as_array()
            .expect("recorded names")
            .iter()
            .map(|name| name.as_str().expect("name").to_owned()),
    )
}

#[test]
fn exposed_pipelines_are_listed_with_pythons_schemas() {
    let Some(rig) = with_exposed() else { return };
    let recorded = tools();
    let at_start = recorded["exposed"]["at_start"].as_array().unwrap();
    let expected = usable(
        at_start
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned()),
    );
    assert!(!expected.is_empty());
    assert_eq!(rig.exposed(), expected);
    for tool in at_start {
        let name = tool["name"].as_str().unwrap();
        if !expected.iter().any(|usable| usable == name) {
            continue;
        }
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
    assert_eq!(inputs, json!({"needed": 7, "unlisted": "synthetic"}));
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
        let reply = rig.call_as(tool, context, json!({"needed": 7}));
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
             WHERE name = 'synthetic-exposed-rename'"#,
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
    rig.start();
    assert_eq!(rig.exposed(), names(&recorded["next_start"]));
}

#[test]
fn one_unusable_pipeline_does_not_hide_the_other_tools() {
    let mut schema = exposed("synthetic-odd-schema");
    schema["inputs"] = json!({"odd": {"type": "synthetic"}});
    let Some(rig) = Rig::new(&[
        exposed("synthetic exposed/odd"),
        schema,
        exposed("synthetic-usable"),
    ]) else {
        return;
    };
    assert_eq!(rig.exposed(), vec!["pipeline:synthetic-usable"]);
    assert_eq!(rig.registry.tools(SERVER).count(), 6 + 13 + 1);
}
