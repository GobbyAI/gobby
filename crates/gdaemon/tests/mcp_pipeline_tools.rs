//! The pipeline execution tools and the exposed pipelines behind the native gateway: `/mcp` and
//! both REST call routes, replayed against the `routes` section of Python's recording
//! `tests/contracts/pipeline_execution/tools.json`.
//!
//! The policy is scripted to allow, so each answer comes from the gateway's argument check or
//! from the tool. A run that cannot reach the isolated test hub fails.

#[path = "../../gpipelines/tests/executor_support/mod.rs"]
mod executor_support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::mcp::ToolFamily;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_pipelines::executions::ExecutionStore;
use gobby_pipelines::executor::{ApprovalManager, BoxFuture, Executor, PipelineLoader};
use gobby_pipelines::mcp::executions::{
    ExecutionControl, ExecutionToolPorts, MachineOwners, PipelineExecutionTools,
};
use gobby_pipelines::resolve::{discover, resolve};
use gobby_pipelines::runs::{ChildRun, MachineOwner, RunControl, RunHost, RunPorts};
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, ListDefinitions, PipelineStore};
use gobby_workflows::evidence::tool_errors::track_executed_gateway_outcome;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::common::rest_fixture::{Fixture, Hub, TICKET, allow};
use crate::mcp_intercept::{CALLER_PROJECT, CALLER_SESSION};
use crate::mcp_session_argument::{
    LogWriter, Logs, Mark, Route, api_key, mcp, mcp_tool, request, rest, send,
};
use executor_support::{
    CHILD, Delivery, Log, MACHINE, ORIGIN, Runner, SYSTEM, Sessions, USER, renderer,
};

const SERVER: &str = "gobby-workflows";
const ODD: &str = "pipeline:synthetic exposed/odd";
const DOORS: [&str; 3] = ["mcp", "rest_call", "rest_path"];

fn recorded() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/contracts/pipeline_execution/tools.json"
    ))
    .expect("the recording")
}

/// Owns every machine and has no agent to stop: no row here cancels a run.
struct Host;

impl RunHost for Host {
    fn lineage(&self, session: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>> {
        Box::pin(async move { Ok(vec![session]) })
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

impl MachineOwners for Host {
    fn owner(&self, _user_id: Option<&str>) -> Arc<dyn MachineOwner> {
        Arc::new(Host)
    }
}

impl MachineOwner for Host {
    fn require_owned(&self, _machine: Uuid) -> BoxFuture<'_, Result<(), &'static str>> {
        Box::pin(async { Ok(()) })
    }
}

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

fn exposed(name: &str, inputs: Value) -> Value {
    json!({
        "name": name,
        "type": "pipeline",
        "expose_as_tool": true,
        "inputs": inputs,
        "steps": [{"id": "produce", "exec": "synthetic echo"}],
    })
}

/// The gateway over the pipeline tools, built as a daemon start builds them.
struct Rig {
    hub: Hub,
    fixture: Fixture,
    control: Arc<RunControl>,
}

impl Rig {
    fn start() -> Self {
        let hub = Hub::start();
        let project: Uuid = CALLER_PROJECT.parse().expect("the caller project");
        sql(
            &hub,
            &format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES
                    ('{USER}', 'pipeline-gateway@example.test', 'Synthetic', 'synthetic');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES
                    ('{MACHINE}', 'synthetic-host', '{USER}');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
                    ('{CALLER_SESSION}', 'external-caller', '{MACHINE}', 'codex', '{project}'),
                    ('{CHILD}', 'external-child', '{MACHINE}', 'pipeline', '{project}'),
                    ('{SYSTEM}', 'external-system', '{MACHINE}', 'system', '{project}'),
                    ('{ORIGIN}', 'external-origin', '{MACHINE}', 'codex', '{project}');"
            ),
        );
        let definitions = Arc::new(PipelineStore::from_shared_pool(Arc::clone(&hub.pool)));
        let (families, control) = hub.runtime.block_on(async {
            for definition in [
                exposed(
                    "synthetic-exposed-inputs",
                    json!({
                        "needed": {"type": "integer", "description": "Synthetic needed input"},
                        "typed": {"type": "boolean", "default": false},
                        "untyped": {"description": "Synthetic untyped input"},
                        "null_default": {"default": null},
                        "bare": "synthetic-bare",
                        "number": 7,
                    }),
                ),
                exposed("synthetic exposed/odd", json!({})),
                exposed(
                    "synthetic-exposed-change",
                    json!({"before": {"type": "integer"}}),
                ),
                exposed(
                    "synthetic-exposed-untyped",
                    json!({"odd": {"type": "synthetic"}, "count": {"type": "integer"}}),
                ),
                exposed("synthetic-exposed-plain", json!({})),
            ] {
                definitions
                    .create(CreateDefinition {
                        project_id: None,
                        name: definition["name"].as_str().expect("a name").to_owned(),
                        description: None,
                        enabled: true,
                        version: "1.0".to_owned(),
                        definition_json: definition,
                        canvas_json: None,
                        source: DefinitionSource::Installed,
                        tags: None,
                    })
                    .await
                    .expect("seed a definition");
            }
            let loader = Arc::new(HubLoader(Arc::clone(&definitions)));
            let sessions = Sessions::new();
            let delivery = Arc::new(Delivery {
                log: Arc::new(Log::default()),
            });
            let store = || ExecutionStore::new(Arc::clone(&hub.pool), Some(project));
            let gate = Arc::new(ApprovalManager::new(store()));
            let executor = Executor::new(store(), renderer(), gate, Runner::new(), SYSTEM)
                .with_loader(loader.clone())
                .with_sessions(sessions.clone())
                .with_delivery(delivery.clone());
            let control = Arc::new(RunControl::new(
                Arc::clone(&hub.pool),
                RunPorts {
                    machine_id: MACHINE,
                    executor,
                    loader,
                    sessions,
                    delivery,
                    host: Arc::new(Host),
                },
            ));
            let rows = definitions
                .list(ListDefinitions::default())
                .await
                .expect("the definitions at the start");
            let family = PipelineExecutionTools::new(
                ExecutionToolPorts {
                    pool: Arc::clone(&hub.pool),
                    control: ExecutionControl::Ready(Arc::clone(&control)),
                    owners: Arc::new(Host),
                },
                discover(&rows, None),
            );
            let families: Vec<Box<dyn ToolFamily>> = vec![Box::new(family)];
            (families, control)
        });
        let fixture = hub
            .runtime
            .block_on(Fixture::serving(&hub, SERVER, families, USER, MACHINE));
        Self {
            hub,
            fixture,
            control,
        }
    }

    /// The raw reply of `door` to a call of `tool`, once a run it started has ended.
    fn call(&self, door: &str, tool: &str, arguments: &Value) -> (u16, Value) {
        let (fixture, project) = (&self.fixture, CALLER_PROJECT);
        let (status, body) = self.hub.runtime.block_on(async {
            let arguments = arguments.clone();
            let (route, name) = match door {
                "mcp" => {
                    // An allow that supplies no argument, so the tool gets the caller's own.
                    let extra = json!({"dispatch_project_id": project, "ticket": TICKET});
                    fixture.decide(allow(SERVER, tool, json!({}), extra));
                    return mcp(fixture, (SERVER, tool), arguments, project).await;
                }
                "rest_call" => (Route::Call, tool.to_owned()),
                _ => (Route::PerTool, quote(tool)),
            };
            let target = (SERVER, name.as_str());
            rest(fixture, route, Mark::Unmarked, target, arguments, project).await
        });
        let body = match door {
            "mcp" => rpc_result(&body),
            _ => body,
        };
        self.settle(&body);
        (status, body)
    }

    fn settle(&self, body: &Value) {
        let text = body.to_string();
        let ended = |id: &str| id.parse().is_ok_and(|id| !self.control.is_active(id));
        let deadline = Instant::now() + Duration::from_secs(10);
        for row in self.executions() {
            while text.contains(&row[0]) && !ended(&row[0]) {
                assert!(Instant::now() < deadline, "the run did not end");
                self.hub
                    .runtime
                    .block_on(async { tokio::time::sleep(Duration::from_millis(5)).await });
            }
        }
    }

    /// Every execution: its id, pipeline and project.
    fn executions(&self) -> Vec<Vec<String>> {
        self.hub.rows(
            "SELECT id::text, pipeline_name, project_id::text FROM pipeline_executions \
             ORDER BY created_at",
        )
    }

    /// Records `result` as the after phase does for `tool`, called with `sent` and dispatched
    /// with `dispatched`.
    fn record(&self, tool: &str, sent: &Value, dispatched: &Value, result: &Value) {
        let [sent, dispatched] =
            [sent, dispatched].map(|arguments| arguments.as_object().expect("the arguments"));
        self.hub
            .runtime
            .block_on(track_executed_gateway_outcome(
                &self.hub.pool,
                CALLER_SESSION.parse().expect("the caller session"),
                (SERVER, tool, sent),
                (SERVER, tool, dispatched),
                result,
                tokio::time::Instant::now() + Duration::from_secs(5),
            ))
            .expect("record the outcome");
    }

    /// The caller session's open tool errors.
    fn recorded_errors(&self) -> Vec<Value> {
        let rows = self.hub.open_tool_errors();
        assert_eq!(rows.len(), 1, "one session holds the record: {rows:?}");
        serde_json::from_str(&rows[0][1]).expect("the records")
    }
}

fn sql(hub: &Hub, statements: &str) {
    connect_readwrite_without_grant(hub.run.url())
        .expect("connect the run database")
        .batch_execute(statements)
        .expect("run fixture SQL");
}

/// Python's `quote(text, safe='')`.
fn quote(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The `result` of a JSON-RPC reply, sent as JSON or as one server-sent event.
fn rpc_result(body: &Value) -> Value {
    let parsed = body.as_str().map(|text| {
        let data = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap_or_else(|| panic!("no event data in {text}"));
        serde_json::from_str::<Value>(data).expect("a JSON-RPC reply")
    });
    parsed.as_ref().unwrap_or(body)["result"].clone()
}

/// The JSON a successful `/mcp` result carries as text, or a REST body itself.
fn payload(body: &Value) -> Value {
    match body["content"][0]["text"].as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
        None => body.clone(),
    }
}

/// The recorder's `_outcome`: the part of a reply that tells a refusal, a tool's own answer
/// and a run apart.
fn outcome(door: &str, (status, body): &(u16, Value)) -> Value {
    if body["isError"] == json!(true) {
        let text = body["content"][0]["text"].as_str().expect("a refusal text");
        let text = text.split("\nCorrect schema:").next();
        return json!({"is_error": true, "error": text});
    }
    let reply = payload(body);
    let known = ["success", "error", "error_code", "detail", "message"];
    let mut fields: Map<String, Value> = known
        .into_iter()
        .filter_map(|key| Some((key.to_owned(), reply.get(key)?.clone())))
        .collect();
    let nested = reply.get("result").filter(|result| result.is_object());
    if let Some(error) = nested.and_then(|result| result.get("error")) {
        fields.insert("result_error".to_owned(), error.clone());
    }
    let result = nested.unwrap_or(&reply);
    for key in ["status", "limit", "offset"] {
        if let Some(value) = result.get(key) {
            fields.insert(key.to_owned(), value.clone());
        }
    }
    if door != "mcp" {
        fields.insert("http_status".to_owned(), json!(status));
    }
    Value::Object(fields)
}

/// Every recorded call answers through each door as Python did, and a refused one starts no
/// run. Python's per-tool route answers 404 for a name with a slash; the native route leaves
/// that path unclaimed and relays it.
#[test]
fn every_door_answers_a_recorded_call_as_python() {
    let rig = Rig::start();
    sql(
        &rig.hub,
        r#"UPDATE pipeline_definitions SET
             definition_json = jsonb_set(definition_json::jsonb, '{inputs}',
               '{"after": {"type": "integer"}}')
             WHERE name = 'synthetic-exposed-change'"#,
    );
    let recorded = recorded();
    let routes = recorded["routes"].as_object().expect("the routes");
    let (mut seen, mut wanted) = (Vec::new(), Vec::new());
    for (case, call) in routes {
        let tool = call["tool"].as_str().expect("a tool");
        for door in DOORS {
            let before = rig.executions().len();
            let relays = rig.fixture.log.relays().len();
            let reply = rig.call(door, tool, &call["arguments"]);
            let label = format!("{case} {door}");
            let started = rig.executions().len() - before;
            let relayed = rig.fixture.log.relays().len() - relays;
            let runs = usize::from(call[door]["status"] == json!("running"));
            seen.push((label.clone(), outcome(door, &reply), started, relayed));
            wanted.push((label, call[door].clone(), runs, 0));
        }
    }
    assert_eq!(seen, wanted);
    let foreign: Vec<_> = rig
        .executions()
        .into_iter()
        .filter(|row| row[2] != CALLER_PROJECT)
        .collect();
    assert_eq!(foreign, Vec::<Vec<String>>::new());
}

#[test]
fn native_rest_path_rejects_a_slash_name_without_relaying() {
    let rig = Rig::start();
    let before = rig.executions();
    let relays = rig.fixture.log.relays();

    let (status, body) = rig.call("rest_path", ODD, &json!({}));

    assert_eq!(
        rig.fixture.log.relays(),
        relays,
        "response: {status} {body}"
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(rig.executions(), before);
}

#[test]
fn native_slash_refusal_preserves_admission_and_proxy_paths() {
    let rig = Rig::start();
    let before = rig.executions();
    rig.hub.runtime.block_on(async {
        let target = format!("/api/mcp/{SERVER}/tools/{}", quote(ODD));
        let anonymous = send(&rig.fixture, request(&target, &[], &json!({}))).await;
        assert_eq!(anonymous.0, 401, "{}", anonymous.1);
        assert!(rig.fixture.log.relays().is_empty());

        let proxy = Fixture::mounted(&rig.hub, GatewayMount::Proxy).await;
        let worker_reply = json!({"worker": true});
        for (fixture, raw, upgrade) in [
            (&proxy, target.clone(), false),
            (&rig.fixture, format!("{target}-unknown"), false),
            (&rig.fixture, format!("{target}%00"), false),
            (&rig.fixture, format!("{target}%FF"), false),
            (&rig.fixture, target.replace("/tools/", "/tools%2F"), false),
            (&rig.fixture, "/api/mcp/other/tools/a%2Fb".to_owned(), false),
            (&rig.fixture, target, true),
        ] {
            fixture.route(&format!("POST {raw}"), 409, worker_reply.clone());
            let relays = fixture.log.relays().len();
            let mut headers = vec![("host", "localhost".to_owned()), api_key()];
            if upgrade {
                headers.extend([
                    ("connection", "upgrade".to_owned()),
                    ("upgrade", "websocket".to_owned()),
                ]);
            }
            let response = send(fixture, request(&raw, &headers, &json!({}))).await;
            assert_eq!(response.0, 409, "{raw}: {}", response.1);
            assert_eq!(response.1, worker_reply, "{raw}");
            let recorded = fixture.log.relays();
            assert_eq!(recorded.len(), relays + 1, "{raw}");
            assert_eq!(recorded[relays].1, raw);
        }
    });
    assert_eq!(rig.executions(), before);
}

/// An integer beyond 64 bits reaches the caller as its exact text through every door.
#[test]
fn every_door_keeps_a_large_integer_exact() {
    let rig = Rig::start();
    let large = ["18446744073709551616", "-9223372036854775809"];
    let arguments = json!({"data": {"above": large[0], "below": large[1], "small": "7"}});
    for door in DOORS {
        let (status, body) = rig.call(door, "pipeline_eval", &arguments);
        let reply = payload(&body);
        let data = reply.get("result").unwrap_or(&reply);
        assert_eq!(
            (status, &data["above"], &data["below"], &data["small"]),
            (200, &json!(large[0]), &json!(large[1]), &json!(7)),
            "{door}: {body}"
        );
    }
}

/// A name with a space and a slash has a schema on both schema doors, equal to Python's.
#[test]
fn an_odd_name_has_its_recorded_schema_on_both_doors() {
    let rig = Rig::start();
    let recorded = recorded();
    let listed = recorded["exposed"]["at_start"]
        .as_array()
        .expect("the recorded list")
        .iter()
        .find(|tool| tool["name"] == json!(ODD))
        .expect("the odd name is recorded")
        .clone();
    let named = json!({"server_name": SERVER, "tool_name": ODD});
    let headers = [
        ("host", "127.0.0.1:60887".to_owned()),
        ("content-type", "application/json".to_owned()),
        api_key(),
    ];
    let (rest, mcp) = rig.hub.runtime.block_on(async {
        let rest = request("/api/mcp/tools/schema", &headers, &named);
        let mut named = named.clone();
        named["session_id"] = json!(CALLER_SESSION);
        (
            send(&rig.fixture, rest).await,
            mcp_tool(&rig.fixture, "get_tool_schema", named).await,
        )
    });
    let mcp = payload(&rpc_result(&mcp.1));
    for (door, reply) in [("rest", &rest.1), ("mcp", &mcp["tool"])] {
        assert_eq!(
            json!({
                "name": reply["name"],
                "description": reply["description"],
                "inputSchema": reply["inputSchema"],
            }),
            listed,
            "{door}: {reply}"
        );
    }
}

/// The shape of a real approval token. The tools refuse an unknown, a used and another
/// project's token with the same text, which names the token to its caller, as in Python.
const REFUSED: &str = "Zx3vQ9sLkT7mWcR2yHnB5dJfGpA8uEoN1iKqV6tXbSw";

/// Every table with a row that holds `text`.
fn tables_holding(hub: &Hub, text: &str) -> Vec<String> {
    let tables = hub.rows(
        "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables \
         WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
    );
    assert!(!tables.is_empty(), "the hub has tables");
    let holds = |table: &String| {
        let count = hub.rows(&format!(
            "SELECT count(*)::text FROM {table} AS held WHERE held::text LIKE '%{text}%'"
        ));
        count[0][0] != "0"
    };
    tables
        .into_iter()
        .map(|row| row[0].clone())
        .filter(holds)
        .collect()
}

/// A refused token goes back to its caller alone: no log line of the call and no row holds it.
#[test]
fn a_refused_token_reaches_no_log_and_no_row() {
    let rig = Rig::start();
    let logs = captured(&rig);
    for tool in ["approve_pipeline", "reject_pipeline"] {
        for door in DOORS {
            let (_, body) = rig.call(door, tool, &json!({"token": REFUSED}));
            assert!(body.to_string().contains(REFUSED), "{tool} {door}: {body}");
        }
    }
    assert_nowhere(&rig, &logs, REFUSED);
}

/// Every log line of the process from here on, at every level. It sees every thread and spawned
/// task, so a test that uses it needs its own process, which nextest gives it.
fn captured(rig: &Rig) -> Logs {
    let logs = Logs::default();
    let writer = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || LogWriter(Arc::clone(&writer)))
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("the process's one capture");
    let spawned = async { tracing::info!("a spawned task is captured") };
    rig.hub
        .runtime
        .block_on(async { tokio::spawn(spawned).await })
        .expect("the spawned task ends");
    logs
}

/// No captured line and no row of the hub holds `token`.
fn assert_nowhere(rig: &Rig, logs: &Logs, token: &str) {
    let logs = String::from_utf8_lossy(&logs.lock().expect("captured logs")).into_owned();
    assert!(logs.contains("a spawned task is captured"), "{logs}");
    assert!(!logs.contains(token), "{logs}");
    assert_eq!(tables_holding(&rig.hub, token), Vec::<String>::new());
}

/// An installed rule may replace the caller's token with another one, which the refusal then
/// quotes. The caller never sent that one, so no door's reply holds it, and the stored failure
/// record, the hub's other rows and the logs hold neither.
#[test]
fn a_token_a_rule_supplied_reaches_no_reply_no_row_and_no_log() {
    const SUPPLIED: &str = "Kd5yRb1TzQe8LhXw3NcVu6MgSa9PfJo0iUt4ErYqCvB";
    let rig = Rig::start();
    let logs = captured(&rig);
    let (sent, supplied) = (json!({"token": REFUSED}), json!({"token": SUPPLIED}));
    for tool in ["approve_pipeline", "reject_pipeline"] {
        for door in DOORS {
            let extra = json!({"dispatch_project_id": CALLER_PROJECT, "ticket": TICKET});
            let rewritten = allow(SERVER, tool, supplied.clone(), extra);
            rig.fixture.decide(rewritten);
            let (fixture, target) = (&rig.fixture, (SERVER, tool));
            let route = match door {
                "rest_call" => Route::Call,
                _ => Route::PerTool,
            };
            let (_, body) = rig.hub.runtime.block_on(async {
                match door {
                    "mcp" => mcp(fixture, target, sent.clone(), CALLER_PROJECT).await,
                    _ => {
                        let mark = Mark::Wrapped;
                        rest(fixture, route, mark, target, sent.clone(), CALLER_PROJECT).await
                    }
                }
            });
            let text = body.to_string();
            assert!(
                text.contains("Invalid or already used approval token: [REDACTED]"),
                "{tool} {door}: {body}"
            );
            assert!(!text.contains(SUPPLIED), "{tool} {door}: {body}");
        }
        let error = format!("refused: {SUPPLIED}, sent: {REFUSED}");
        let refused = json!({"success": false, "error": error});
        rig.record(tool, &sent, &supplied, &refused);
    }
    let recorded = rig.recorded_errors();
    let errors: Vec<_> = recorded.iter().map(|record| &record["error"]).collect();
    assert_eq!(errors, ["refused: [REDACTED], sent: [REDACTED]"; 2]);
    for token in [SUPPLIED, REFUSED] {
        assert_nowhere(&rig, &logs, token);
    }
}

/// The after phase records a failed call in the session's variables. The token of a refused
/// approval must not be part of that record.
#[test]
fn the_failure_record_of_a_refused_approval_holds_no_token() {
    let rig = Rig::start();
    let arguments = json!({"token": REFUSED});
    for tool in ["approve_pipeline", "reject_pipeline"] {
        let (_, body) = rig.call("rest_call", tool, &arguments);
        let result = body.get("result").unwrap_or(&body);
        assert!(result.to_string().contains(REFUSED), "{tool}: {body}");
        rig.record(tool, &arguments, &arguments, result);
    }
    let recorded = rig.recorded_errors();
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert_eq!(tables_holding(&rig.hub, REFUSED), Vec::<String>::new());
}
