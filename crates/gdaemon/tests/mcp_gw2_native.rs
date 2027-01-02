//! Native tools under real agent tokens through the full daemon: the Native column of the
//! cases `mcp_gw2_agent` runs against a Proxy tool, and the recorded calls of a Native tool.
//!
//! Two of the Tasks family's reads are compiled Native. The gateway writes one metrics event
//! for each Native dispatch, before the call answers, with the session and project its handler
//! was given. Python writes the same event for a tool it runs itself, so each case also counts
//! the tools Python's own registry ran.
#![cfg(unix)]

use std::time::{Duration, Instant};

use gobby_core::process_identity::process_birth_identity;
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_daemon::lifecycle::worker_exchange::INVOKE_DEADLINE;
use gobby_daemon::mcp::preflight::PREFLIGHT_TIMEOUT;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    AgentSession, GatewayHarness, HarnessOptions, NATIVE_EXTERNAL_FIXTURE, POLICY_PROBE_BOOTSTRAP,
    RECORDING_TEMPLATE, RECORDING_TOOL, SEED_MACHINE_ID, SEED_PROJECT_ID, seed_project,
    seed_recording_server, seed_recording_template,
};
use crate::mcp_gw2_agent::{
    CALL_PATH, Counts, MARKS, Mark, NOTHING, OPEN_ERRORS, OTHER_PROJECT, assert_blocked,
    assert_completed, call as call_recording, cancel, counts, events, mark, poll_fixture, post,
    sessions_with_variables, stored_state, with,
};
use crate::mcp_gw2_harness::create_rule;

const TASKS: &str = "gobby-tasks";
const GET_TASK: &str = "get_task";
const OPS: &str = "gobby-tasks-ops";
/// Reads a table the decision does not, so a lock on that table holds the running tool only.
const GET_FILES: &str = "get_affected_files";
/// The agents' project's first task, and the other project's. Both are `#1` in their project.
const TASK: &str = "7e000000-0000-4000-8000-000000000b01";
const OTHER_TASK: &str = "7e000000-0000-4000-8000-000000000b02";
/// The global project's first task.
const GLOBAL_TASK: &str = "7e000000-0000-4000-8000-000000000b03";
const TASK_REF: &str = "#1";
const NATIVE_HITS: &str = "fixture_native_gateway_hits";
const NATIVE_PROJECT: &str = "fixture_native_gateway_project";
const MEMORY: &str = "gobby-memory";
const RELATED: &str = "get_related_memories";

#[test]
fn production_serve_owns_the_external_mcp_dispatch_by_default() {
    let harness = GatewayHarness::start_production(HarnessOptions {
        configure: Some(Box::new(|context| {
            crate::mcp_gw2_stdio::configure_proxy_hooks(context.home)?;
            seed_recording_server(context)?;
            seed_recording_template(context)
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: false,
        connect_fixture: false,
    });
    let (status, reply) = harness.get("/api/mcp/servers");
    assert_eq!(status, 200, "server listing answered {reply}");
    assert_listed_once(&reply["servers"], WORKER_ONLY_SERVER);

    let agent = harness.agent_session(SEED_PROJECT_ID);
    let before = mark(&harness);
    assert_completed(
        &call_recording(&harness, &agent, "reply", "daemon-owned fixture"),
        "daemon-owned fixture",
    );
    assert_eq!(events(&harness, &before, "op").len(), 1, "one policy pass");
    assert!(events(&harness, &before, "dispatch").is_empty());
    let pid = harness.recording_server_pid();
    let child = process_birth_identity(pid).expect("the server stays alive for reuse");
    drop(harness);
    assert!(
        poll_fixture(Instant::now() + Duration::from_secs(5), || {
            (process_birth_identity(pid).as_ref() != Some(&child)).then_some(())
        })
        .is_some(),
        "the daemon shut down the stdio child",
    );
}

fn external_harness(native_tools: &[&str]) -> GatewayHarness {
    GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                crate::mcp_gw2_stdio::configure_proxy_hooks(context.home)?;
                seed_recording_server(context)?;
                seed_recording_template(context)
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        native_tools,
    )
}

/// The recorded REST call of an external tool, against the recorder's own server.
#[cfg(feature = "mcp-fixture")]
#[test]
fn a_rest_call_of_an_external_server_answers_as_recorded() {
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                crate::mcp_gw2_stdio::configure_proxy_hooks(context.home)?;
                crate::common::gw2_harness::seed_recorded_stdio_server(context, "mux-stdio")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[NATIVE_EXTERNAL_FIXTURE],
    );
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/mux_rest_call_stdio_fixed.json"
    ))
    .expect("the recording");
    let before = mark(&harness);
    let (status, answer) = post(
        &harness,
        recording["request"]["path"].as_str().expect("a path"),
        &[(
            "authorization",
            format!("Bearer {}", harness.operator_key()),
        )],
        &recording["request"]["body"],
    );
    assert_eq!(json!(status), recording["response"]["status"]);
    assert_eq!(answer, recording["response"]["body"]);
    assert_eq!(
        events(&harness, &before, "dispatch").len(),
        0,
        "the worker dispatches nothing"
    );
}

#[test]
fn serve_external_mcp_scopes_cancellation_before_and_after_send() {
    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let other = harness.agent_session(SEED_PROJECT_ID);
    let before = mark(&harness);
    assert_eq!(
        cancel(&harness, &agent, "before-send"),
        (200, json!({"cancelled": true})),
    );
    let (_, reply) = call_recording(&harness, &agent, "before-send", "do not send");
    assert_eq!(reply["error_code"], "CANCELLED", "{reply}");
    assert_eq!(counts(&harness, &before), NOTHING);

    assert_completed(
        &call_recording(&harness, &agent, "warmup", "start the child"),
        "start the child",
    );
    let handled = harness.recorded_calls().len();
    let (reply, own_cancel) = std::thread::scope(|scope| {
        let held = harness.hold_recording_tool();
        let running = scope.spawn(|| call_recording(&harness, &agent, "running", "hold"));
        poll_fixture(Instant::now() + Duration::from_secs(30), || {
            (harness.recorded_calls().len() > handled || running.is_finished()).then_some(())
        })
        .expect("the child received the call");
        if running.is_finished() {
            panic!("the call did not stay held: {:?}", running.join());
        }
        assert_eq!(
            cancel(&harness, &other, "running"),
            (200, json!({"cancelled": true})),
        );
        assert!(
            !running.is_finished(),
            "another session cannot cancel this call"
        );
        let own_cancel = cancel(&harness, &agent, "running");
        drop(held);
        (running.join().expect("the call answers"), own_cancel)
    });
    assert_eq!(own_cancel, (200, json!({"cancelled": true})));
    assert_eq!(reply.1["error_code"], "CANCELLED", "{reply:?}");
}

/// The management tool that connects a server before it answers.
const ADD_SERVER: (&str, &str) = ("gobby", "add_mcp_server");
const REFRESH_TIMEOUT: &str = "mcp_client_proxy.refresh_timeout";

#[test]
fn a_management_tool_connects_a_server_on_the_gateways_backend() {
    let harness = management_harness();
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let before = mark(&harness);
    assert!(
        add_recording_server(&harness, "fixture-added"),
        "the management tool reaches an external backend"
    );
    let child = harness.recording_server_pid();
    let answered = post(
        &harness,
        CALL_PATH,
        &agent.headers(),
        &json!({
            "server_name": "fixture-added",
            "tool_name": RECORDING_TOOL,
            "arguments": {"payload": "same child"},
        }),
    );
    assert_completed(&answered, "same child");
    assert_eq!(
        harness.recording_server_pid(),
        child,
        "the call reuses the connection the management tool opened"
    );
    assert_eq!(
        events(&harness, &before, "call_request").len(),
        0,
        "the worker dispatches neither call"
    );
}

/// The project in the body selects where a built-in tool writes and where an external server
/// is looked up. An agent's calls stay in its own project.
#[test]
fn an_operators_call_runs_in_the_project_its_body_names() {
    let harness = management_harness();
    let (server, tool) = ADD_SERVER;
    let name = "fixture-owned";
    assert!(add_server(
        &harness,
        name,
        &json!({
            "server_name": server,
            "tool_name": tool,
            "project_id": SEED_PROJECT_ID,
            "arguments": {"name": name, "template": RECORDING_TEMPLATE},
        }),
    ));
    let call = |project: Option<&str>| {
        let mut body = json!({
            "server_name": name,
            "tool_name": RECORDING_TOOL,
            "arguments": {"payload": "own project"},
        });
        if let Some(project) = project {
            body["project_id"] = json!(project);
        }
        body
    };
    let operator = operator_headers(&harness);
    assert_completed(
        &post(&harness, CALL_PATH, &operator, &call(Some(SEED_PROJECT_ID))),
        "own project",
    );
    let (_, unscoped) = post(&harness, CALL_PATH, &operator, &call(None));
    assert_ne!(
        unscoped["success"], true,
        "the global project does not see another project's server: {unscoped}"
    );
    assert_eq!(
        post(&harness, CALL_PATH, &operator, &call(Some(OTHER_PROJECT))),
        (400, project_unresolved()),
        "a project that does not exist"
    );
    let agent = harness.agent_session(SEED_PROJECT_ID);
    assert_completed(
        &post(
            &harness,
            CALL_PATH,
            &agent.headers(),
            &call(Some(OTHER_PROJECT)),
        ),
        "own project",
    );
}

fn project_unresolved() -> Value {
    json!({"detail": {
        "success": false,
        "error": "project_scope_unresolved",
        "error_code": "project_scope_unresolved",
    }})
}

/// `#1` names a task in the project the call names. Without one it names no task, although
/// the global project has a `#1` of its own.
#[test]
fn an_operators_numbered_task_is_never_looked_up_in_the_global_project() {
    let harness = native_harness();
    seed_tasks(&harness);
    seed_task(&harness, GLOBAL_TASK, GLOBAL_PROJECT_ID);
    let operator = operator_headers(&harness);
    let mut body = call_body(TASKS, GET_TASK, TASK_REF);
    for scope in [Value::Null, json!("global")] {
        body["scope"] = scope;
        let (_, answer) = post(&harness, CALL_PATH, &operator, &body);
        assert!(
            answer["result"]["id"].is_null() && !answer.to_string().contains(GLOBAL_TASK),
            "a call without a project read a task: {answer}"
        );
    }
    body["scope"] = Value::Null;
    body["project_id"] = json!(SEED_PROJECT_ID);
    assert_read(&post(&harness, CALL_PATH, &operator, &body));
}

#[test]
fn a_published_configuration_change_reaches_a_tool_call() {
    let harness = management_harness();
    assert!(
        add_recording_server(&harness, "fixture-before"),
        "the default budget connects the server"
    );
    // No process starts and lists its tools within one millisecond.
    publish_refresh_timeout(&harness, 0.001);
    wait_for_connected(&harness, "short", false);
    publish_refresh_timeout(&harness, 300.0);
    wait_for_connected(&harness, "restored", true);
}

fn management_harness() -> GatewayHarness {
    let (server, tool) = ADD_SERVER;
    external_harness(&[NATIVE_EXTERNAL_FIXTURE, &format!("{server}:{tool}")])
}

/// The headers of an operator's call that names no session and no project.
fn operator_headers(harness: &GatewayHarness) -> [(&'static str, String); 1] {
    [(
        "authorization",
        format!("Bearer {}", harness.operator_key()),
    )]
}

/// Adds the recording server once more under `name`, and answers whether it connected.
fn add_recording_server(harness: &GatewayHarness, name: &str) -> bool {
    let (server, tool) = ADD_SERVER;
    add_server(
        harness,
        name,
        &json!({
            "server_name": server,
            "tool_name": tool,
            "arguments": {
                "name": name,
                "template": RECORDING_TEMPLATE,
                "scope": "global",
            },
        }),
    )
}

/// Sends the operator's call `body`, which adds the server `name`, and answers whether it
/// connected.
fn add_server(harness: &GatewayHarness, name: &str, body: &Value) -> bool {
    let (status, answer) = post(harness, CALL_PATH, &operator_headers(harness), body);
    assert_eq!(status, 200, "adding {name} answered {answer}");
    assert_eq!(answer["success"], true, "adding {name} answered {answer}");
    answer["result"]["connected"]
        .as_bool()
        .expect("the add answers its connection state")
}

fn publish_refresh_timeout(harness: &GatewayHarness, seconds: f64) {
    let path = gobby_runtime::PUBLIC_CONFIG_VALUES_PATH;
    let operator = json!({"Authorization": format!("Bearer {}", harness.operator_key())});
    let (status, current) = harness.request("GET", path, operator.clone(), Value::Null);
    assert_eq!(status, 200, "reading the configuration answered {current}");
    let (status, applied) = harness.request(
        "PATCH",
        path,
        operator,
        json!({
            "expected_revision": current["revision"],
            "values": {REFRESH_TIMEOUT: seconds},
        }),
    );
    assert_eq!(status, 200, "publishing {seconds} answered {applied}");
}

/// Adds servers until one answers `connected`. Serve reads a published change within seconds.
fn wait_for_connected(harness: &GatewayHarness, prefix: &str, connected: bool) {
    let mut added = 0;
    poll_fixture(Instant::now() + Duration::from_secs(60), || {
        added += 1;
        if add_recording_server(harness, &format!("fixture-{prefix}-{added}")) == connected {
            return Some(());
        }
        std::thread::sleep(Duration::from_secs(1));
        None
    })
    .unwrap_or_else(|| panic!("no add answered connected={connected} after {added} adds"));
}

#[path = "mcp_gw2_native/agent_block_list.rs"]
mod agent_block_list;
#[path = "mcp_gw2_native/managed_gmcp.rs"]
mod managed_gmcp;
#[path = "mcp_gw2_native/native_cold_evaluation.rs"]
mod native_cold_evaluation;
#[path = "mcp_gw2_native_deadline.rs"]
mod native_deadline;
#[path = "mcp_gw2_native_external_cut.rs"]
mod native_external_cut;
#[path = "mcp_gw2_native_rule_calls.rs"]
mod native_rule_calls;
#[path = "mcp_gw2_native_successor.rs"]
mod native_successor;
#[path = "mcp_gw2_native_task_reads.rs"]
mod native_task_reads;

/// A harness on the native mount with [`GET_TASK`] and [`GET_FILES`] compiled Native.
fn native_harness() -> GatewayHarness {
    gateway_harness(false)
}

fn gateway_harness(proxy_hooks: bool) -> GatewayHarness {
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(move |context| {
                if proxy_hooks {
                    crate::mcp_gw2_stdio::configure_proxy_hooks(context.home)?;
                }
                seed_project(context, OTHER_PROJECT, "fixture-other")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[
            &format!("{TASKS}:{GET_TASK}"),
            &format!("{OPS}:{GET_FILES}"),
        ],
    );
    if !proxy_hooks {
        create_rule(
            &harness,
            "fixture-native-gateway-witness",
            json!({
                "event": "before_tool",
                "when": "event.metadata.get('_mcp_proxy_direct_before_tool') is True",
                "effects": [
                    {"type": "set_variable", "variable": NATIVE_HITS,
                     "value": format!("variables.get('{NATIVE_HITS}', 0) + 1")},
                    {"type": "set_variable", "variable": NATIVE_PROJECT, "value": "project.get('id')"},
                ],
            }),
        );
    }
    harness
}

/// Seeds [`TASK`] and [`OTHER_TASK`]. Each description is over the offload threshold, so a
/// [`GET_TASK`] that ran leaves a stored result.
fn seed_tasks(harness: &GatewayHarness) {
    seed_task(harness, TASK, SEED_PROJECT_ID);
    seed_task(harness, OTHER_TASK, OTHER_PROJECT);
    harness.execute(
        "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
         VALUES ($1::text::uuid, 'src/fixture.rs', 'manual')",
        &[&TASK],
    );
}

/// Seeds `task` as the first task of `project`.
fn seed_task(harness: &GatewayHarness, task: &str, project: &str) {
    let description = "stored-row ".repeat(2_000);
    harness.execute(
        "INSERT INTO tasks (id, project_id, title, description, priority, task_type,
                            review_status, category, review_fail_count, seq_num, path_cache)
         VALUES ($1::text::uuid, $2::text::uuid, 'Synthetic native task', $3, 2, 'task',
                 'pending', 'code', 0, 1, '1')",
        &[&task, &project, &description],
    );
}

/// One Native dispatch: its tool, and the project and session its handler was given.
type Run = (String, Option<String>, Option<String>);

/// The run of `tool` in `session` and the agents' project.
fn run(tool: &str, session: &str) -> Run {
    (
        tool.to_owned(),
        Some(SEED_PROJECT_ID.to_owned()),
        Some(session.to_owned()),
    )
}

/// Every metrics event of the two Native tools, in order.
fn metrics(harness: &GatewayHarness) -> Vec<Run> {
    harness
        .query(
            "SELECT name, project_id::text, session_id::text FROM metrics_events
             WHERE event_type = 'tool_call' AND server_name IN ($1, $2) AND name IN ($3, $4)
             ORDER BY id",
            &[&TASKS, &OPS, &GET_TASK, &GET_FILES],
        )
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

/// How often Python's own registry ran either tool.
fn python_runs(harness: &GatewayHarness) -> usize {
    harness
        .backend_log()
        .iter()
        .filter(|record| {
            record["event"] == "internal_call"
                && (record["tool_name"] == GET_TASK || record["tool_name"] == GET_FILES)
        })
        .count()
}

/// Where every count stood before a request.
struct Before {
    policy: Mark,
    metrics: usize,
    python: usize,
    native_hits: Option<i64>,
}

fn before(harness: &GatewayHarness) -> Before {
    before_with_hits(harness, Some(native_hits(harness)))
}

fn before_with_hits(harness: &GatewayHarness, native_hits: Option<i64>) -> Before {
    Before {
        policy: mark(harness),
        metrics: metrics(harness).len(),
        python: python_runs(harness),
        native_hits,
    }
}

fn native_hits(harness: &GatewayHarness) -> i64 {
    harness.query(
        "SELECT COALESCE(sum((variables->>$1)::bigint), 0)::bigint FROM session_variables",
        &[&NATIVE_HITS],
    )[0]
    .get(0)
}

fn native_pass_delta(harness: &GatewayHarness, before: &Before) -> usize {
    assert!(
        events(harness, &before.policy, "op").is_empty(),
        "a worker policy op ran"
    );
    let baseline = before
        .native_hits
        .expect("Native before-tool counter baseline");
    usize::try_from(native_hits(harness) - baseline).expect("the Native counter did not decrease")
}

/// Asserts what the one request since `before` did: `expected` of the gateway's and Python's
/// counts, the Native dispatches `runs`, and no run by Python.
fn assert_did(
    harness: &GatewayHarness,
    before: &Before,
    expected: &Counts,
    runs: &[Run],
    case: &str,
) {
    let mut observed = counts(harness, &before.policy);
    if before.native_hits.is_some() {
        observed = observed.with_policy_passes(native_pass_delta(harness, before));
    }
    assert_eq!(&observed, expected, "{case}");
    assert_eq!(
        metrics(harness)[before.metrics..],
        *runs,
        "the Native dispatches: {case}"
    );
    assert_eq!(
        python_runs(harness),
        before.python,
        "Python ran neither tool: {case}"
    );
}

/// One before-tool pass for a Native REST agent call whose caller is resolved in Rust.
fn native_rest_policy_pass() -> Counts {
    NOTHING.with_policy_passes(1)
}

/// The body that calls `server`'s `tool` for `task` through the call route.
fn call_body(server: &str, tool: &str, task: &str) -> Value {
    json!({"server_name": server, "tool_name": tool, "arguments": {"task_id": task}})
}

/// `agent`'s call of `server`'s `tool` for [`TASK`] under `call_id`.
fn call(
    harness: &GatewayHarness,
    agent: &AgentSession,
    call_id: &str,
    (server, tool): (&str, &str),
) -> (u16, Value) {
    let headers = with(agent.headers(), "x-gobby-call-id", call_id);
    post(
        harness,
        CALL_PATH,
        &headers,
        &call_body(server, tool, TASK_REF),
    )
}

/// Asserts that a [`GET_TASK`] call succeeded and read [`TASK`], inline or in its stored
/// result's preview.
fn assert_read((status, answer): &(u16, Value)) {
    let text = answer.to_string();
    let shown: String = text.chars().take(400).collect();
    assert_eq!(
        (*status, &answer["success"]),
        (200, &json!(true)),
        "{shown}"
    );
    assert!(
        text.contains(TASK) && !text.contains(OTHER_TASK),
        "the call read the agents' project's task: {shown}"
    );
}

#[test]
fn a_full_task_read_offloads_the_complete_native_reply() {
    let harness = native_harness();
    seed_tasks(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let mut body = call_body(TASKS, GET_TASK, TASK_REF);
    body["arguments"]["brief"] = json!(false);

    let start = before(&harness);
    let (status, answer) = post(&harness, CALL_PATH, &agent.headers(), &body);
    assert_eq!((status, &answer["success"]), (200, &json!(true)));
    assert_eq!(answer["result"]["offloaded"], true);
    let result_id = answer["result"]["result_id"]
        .as_str()
        .expect("the gateway returned the stored result identifier");
    let rows = harness.query(
        "SELECT content, total_chars, stored_chars FROM tool_results
         WHERE id::text = $1 AND project_id::text = $2 AND session_id::text = $3
           AND server_name = $4 AND tool_name = $5",
        &[
            &result_id,
            &SEED_PROJECT_ID,
            &agent.session_id,
            &TASKS,
            &GET_TASK,
        ],
    );
    assert_eq!(rows.len(), 1);
    let content: String = rows[0].get(0);
    let total: i64 = rows[0].get(1);
    let stored: i32 = rows[0].get(2);
    assert_eq!(total, i64::from(stored));
    let task: Value =
        serde_json::from_str(&content).expect("stored result is a complete JSON task");
    assert_eq!(task["id"], TASK);
    assert_eq!(task["description"], "stored-row ".repeat(2_000));
    assert_eq!(
        task["dependencies"],
        json!({"blocked_by": [], "blocking": []})
    );
    assert_eq!(task["attestations"], json!([]));
    assert_eq!(task["receipts"], json!([]));
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &[run(GET_TASK, &agent.session_id)],
        "the full task read",
    );

    // Python admits a task write from a session whose definition is active.
    const WRITER: &str = "fixture-task-writer";
    harness.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb, true)",
        &[
            &SEED_PROJECT_ID,
            &WRITER,
            &json!({"capabilities": [], "surfaces": [], "workflows": {"rule_selectors": {}}})
                .to_string(),
        ],
    );
    harness.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)
         ON CONFLICT (session_id) DO UPDATE
         SET variables = session_variables.variables || EXCLUDED.variables",
        &[
            &agent.session_id,
            &json!({"_agent_type": WRITER}).to_string(),
        ],
    );
    let python_writes = || {
        let log = harness.backend_log();
        log.iter()
            .filter(|record| {
                record["event"] == "internal_call" && record["tool_name"] == "update_task"
            })
            .count()
    };
    assert_eq!(python_writes(), 0);
    let python_before = python_runs(&harness);
    let (status, updated) = post(
        &harness,
        CALL_PATH,
        &agent.headers(),
        &json!({
            "server_name": TASKS,
            "tool_name": "update_task",
            "arguments": {"task_id": TASK, "title": "Updated by the Python Tasks tool"},
        }),
    );
    assert_eq!(
        (status, &updated["success"]),
        (200, &json!(true)),
        "{updated}"
    );
    assert_eq!(python_writes(), 1, "Python ran the write");
    let (status, answer) = post(&harness, CALL_PATH, &agent.headers(), &body);
    assert_eq!((status, &answer["success"]), (200, &json!(true)));
    let fresh_id = answer["result"]["result_id"]
        .as_str()
        .expect("the next read returned a stored result identifier");
    assert_ne!(fresh_id, result_id);
    let rows = harness.query(
        "SELECT content FROM tool_results WHERE id::text = $1",
        &[&fresh_id],
    );
    let content: String = rows[0].get(0);
    let fresh: Value = serde_json::from_str(&content).expect("the fresh task is complete JSON");
    assert_eq!(fresh["title"], "Updated by the Python Tasks tool");
    assert_eq!(python_runs(&harness), python_before, "Python ran a read");
    harness.teardown();
}

/// Asserts that a [`GET_FILES`] call answered [`TASK`]'s one file.
fn assert_files((status, answer): &(u16, Value)) {
    assert_eq!(*status, 200, "the call answered {answer}");
    let result = &answer["result"];
    assert_eq!(
        (
            &answer["success"],
            &result["task_id"],
            &result["count"],
            &result["files"][0]["file_path"],
        ),
        (
            &json!(true),
            &json!(TASK),
            &json!(1),
            &json!("src/fixture.rs")
        ),
        "the call answered {answer}"
    );
}

/// Creates the rule that counts in [`MARKS`] each before pass over a call for [`TASK_REF`].
fn create_counting_rule(harness: &GatewayHarness) {
    create_rule(
        harness,
        "fixture-count-native-passes",
        json!({
            "event": "before_tool",
            "when": format!("tool_input.get('task_id') == '{TASK_REF}'"),
            "effects": [{
                "type": "set_variable",
                "variable": MARKS,
                "value": format!("variables.get('{MARKS}', 0) + 1"),
            }],
        }),
    );
}

/// The transactions that wait for `holder`, each by its backend and start: a pooled backend
/// serves many.
fn blocked_by(harness: &GatewayHarness, holder: i32) -> Vec<String> {
    harness
        .query(
            "SELECT concat_ws(' ', pid, xact_start) FROM pg_stat_activity
             WHERE wait_event_type = 'Lock' AND $1 = ANY (pg_blocking_pids(pid))
             ORDER BY 1",
            &[&holder],
        )
        .iter()
        .map(|row| row.get(0))
        .collect()
}

fn backend_pid(transaction: &mut postgres::Transaction<'_>) -> i32 {
    transaction
        .query_one("SELECT pg_backend_pid()", &[])
        .expect("the holder's backend")
        .get(0)
}

// ---------------------------------------------------------------------------------------
// The cancel fence.

/// Runs `agent`'s [`GET_FILES`] call under `call_id` with its handler held at its read, runs
/// `while_held`, releases the read, and answers both.
fn while_running<T>(
    harness: &GatewayHarness,
    agent: &AgentSession,
    call_id: &str,
    while_held: impl FnOnce() -> T,
) -> ((u16, Value), T) {
    std::thread::scope(|scope| {
        // Dropped before the scope joins the call, on a failed assertion too.
        let mut connection = harness.connect();
        let mut holder = connection.transaction().expect("begin the holder");
        holder
            .batch_execute("LOCK TABLE task_affected_files IN ACCESS EXCLUSIVE MODE")
            .expect("lock the table the handler reads");
        let holder_pid = backend_pid(&mut holder);
        let running = scope.spawn(|| call(harness, agent, call_id, (OPS, GET_FILES)));
        while blocked_by(harness, holder_pid).is_empty() {
            assert!(
                !running.is_finished(),
                "the call ended before its handler read: {:?}",
                running.join()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let seen = while_held();
        assert!(!running.is_finished(), "the held call is still running");
        holder.rollback().expect("release the table");
        (running.join().expect("the released call answers"), seen)
    })
}

#[test]
fn an_agents_cancel_before_its_native_call_answers_cancelled_and_dispatches_nothing() {
    let harness = native_harness();
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);

    let start = before(&harness);
    let state = stored_state(&harness);
    assert_eq!(
        cancel(&harness, &agent, "cancelled-first"),
        (200, json!({"cancelled": true})),
        "the cancel of an id the session has not used"
    );
    assert_eq!(
        call(&harness, &agent, "cancelled-first", (TASKS, GET_TASK)),
        (
            200,
            json!({
                "success": false,
                "error": "Tool call was cancelled before it ran",
                "error_code": "CANCELLED",
                "server_name": TASKS,
                "tool_name": GET_TASK,
                "fallback_suggestions": [],
            })
        ),
        "the call whose id is already cancelled"
    );
    assert_did(&harness, &start, &NOTHING, &[], "the cancelled call");
    assert_eq!(stored_state(&harness), state);

    let start = before(&harness);
    assert_read(&call(
        &harness,
        &agent,
        "never-cancelled",
        (TASKS, GET_TASK),
    ));
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &[run(GET_TASK, &agent.session_id)],
        "a fresh id",
    );
    assert_ne!(stored_state(&harness), state, "a call that ran leaves rows");
    harness.teardown();
}

#[test]
fn an_agents_cancel_of_its_running_native_call_answers_false_and_the_call_completes() {
    let harness = native_harness();
    seed_tasks(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let start = before(&harness);
    let (called, cancelled) = while_running(&harness, &agent, "running", || {
        cancel(&harness, &agent, "running")
    });
    assert_eq!(cancelled, (200, json!({"cancelled": false})));
    assert_files(&called);
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &[run(GET_FILES, &agent.session_id)],
        "the running call",
    );
    harness.teardown();
}

#[test]
fn another_agents_cancel_never_reaches_the_callers_own_native_ids() {
    let harness = native_harness();
    seed_tasks(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let other = harness.agent_session(SEED_PROJECT_ID);

    // Before the call: the id is unknown in the canceller's namespace and is cancelled there.
    let start = before(&harness);
    assert_eq!(
        cancel(&harness, &other, "cancelled-elsewhere"),
        (200, json!({"cancelled": true}))
    );
    assert_files(&call(
        &harness,
        &agent,
        "cancelled-elsewhere",
        (OPS, GET_FILES),
    ));
    let runs = [run(GET_FILES, &agent.session_id)];
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &runs,
        "before the call",
    );

    // While the call runs, with an id no one has cancelled.
    let start = before(&harness);
    let (called, cancelled) = while_running(&harness, &agent, "running-elsewhere", || {
        cancel(&harness, &other, "running-elsewhere")
    });
    assert_eq!(cancelled, (200, json!({"cancelled": true})));
    assert_files(&called);
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &runs,
        "during the call",
    );
    harness.teardown();
}

// ---------------------------------------------------------------------------------------
// The session and project a Native handler is given.

#[test]
fn a_cleared_panes_native_call_runs_as_its_runs_successor_session() {
    let harness = native_harness();
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let successor = harness.clear(&agent);

    let start = before(&harness);
    let called = call(&harness, &agent, "after-clear", (TASKS, GET_TASK));
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &[run(GET_TASK, &successor)],
        "the call after the clear",
    );
    assert_read(&called);
    assert_eq!(
        harness.stored_variable(&successor, MARKS),
        Some(json!(1)),
        "the rule wrote once, on the successor"
    );
    assert_eq!(
        sessions_with_variables(&harness),
        [successor],
        "no other session has a row"
    );
    harness.teardown();
}

/// How many results the Native handler stored; a [`GET_TASK`] that ran leaves one.
fn stored_results(harness: &GatewayHarness) -> i64 {
    harness.query("SELECT count(*) FROM tool_results", &[])[0].get(0)
}

/// Verifies the refusal produced no native dispatch, stored result, or Python tool run.
fn assert_no_tool_run(harness: &GatewayHarness, start: &Before, case: &str) {
    assert_eq!(
        metrics(harness)[start.metrics..],
        [],
        "the Native dispatches: {case}"
    );
    assert_eq!(stored_results(harness), 0, "no stored result: {case}");
    assert_eq!(
        python_runs(harness),
        start.python,
        "Python ran neither tool: {case}"
    );
}

/// Clears `agent`'s pane, then moves the run's successor session to another machine.
fn clear_onto_another_machine(harness: &GatewayHarness, agent: &AgentSession) -> String {
    const OTHER_MACHINE: &str = "21000000-0000-4000-8000-0000000000f2";
    let successor = harness.clear(agent);
    harness.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         SELECT $1::text::uuid, 'fixture-other-machine', owner_user_id
         FROM machines WHERE id = $2::text::uuid",
        &[&OTHER_MACHINE, &SEED_MACHINE_ID],
    );
    harness.execute(
        "UPDATE sessions SET machine_id = $1::text::uuid WHERE id = $2::text::uuid",
        &[&OTHER_MACHINE, &successor],
    );
    successor
}

/// A token can speak only for its own session or its run's recorded successor: naming an
/// unrelated session runs nothing.
#[test]
fn a_native_call_naming_an_unrelated_session_is_refused_and_runs_no_tool() {
    let harness = native_harness();
    seed_tasks(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let other = harness.agent_session(SEED_PROJECT_ID);
    let headers = with(
        with(agent.headers(), "x-gobby-call-id", "unrelated"),
        "x-gobby-session-id",
        &other.session_id,
    );

    let start = before(&harness);
    let called = post(
        &harness,
        CALL_PATH,
        &headers,
        &call_body(TASKS, GET_TASK, TASK_REF),
    );
    assert_eq!(
        called,
        (
            401,
            json!({"error": "Request rejected", "code": "identity_mismatch"})
        ),
        "unrelated session"
    );
    assert_no_tool_run(&harness, &start, "an unrelated session");
    harness.teardown();
}

/// A run's successor on another machine is not the run's: the token's machine binds it.
#[test]
fn a_cleared_panes_native_call_whose_successor_is_on_another_machine_runs_no_tool() {
    let harness = native_harness();
    seed_tasks(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    clear_onto_another_machine(&harness, &agent);

    let start = before(&harness);
    let called = call(&harness, &agent, "other-machine", (TASKS, GET_TASK));
    assert_eq!(
        called,
        (403, json!({"detail": "Invalid agent run identity"})),
        "other machine"
    );
    assert_no_tool_run(&harness, &start, "a successor on another machine");
    harness.teardown();
}

/// Only a live run with a mutual link names a successor: a finished run, or a successor that
/// does not name the run, runs nothing.
#[test]
fn a_cleared_panes_native_call_without_a_live_mutual_link_runs_no_tool() {
    let breaks: [(&str, &str, (u16, Value)); 2] = [
        (
            "a finished run",
            "UPDATE agent_runs SET status = 'completed' WHERE child_session_id = $1::text::uuid",
            (
                401,
                json!({"error": "Request rejected", "code": "run_inactive"}),
            ),
        ),
        (
            "a successor that does not name the run",
            "UPDATE sessions SET agent_run_id = NULL WHERE id = $1::text::uuid",
            (403, json!({"detail": "Invalid agent run identity"})),
        ),
    ];
    for (case, statement, refusal) in breaks {
        let harness = native_harness();
        seed_tasks(&harness);
        let agent = harness.agent_session(SEED_PROJECT_ID);
        let successor = harness.clear(&agent);
        harness.execute(statement, &[&successor]);

        let start = before(&harness);
        let called = call(&harness, &agent, "no-link", (TASKS, GET_TASK));
        assert_eq!(called, refusal, "{case}");
        assert_no_tool_run(&harness, &start, case);
        harness.teardown();
    }
}

/// A foreign-machine successor fails caller identity validation before policy or dispatch.
#[test]
fn a_refused_successor_gets_the_fixed_pre_dispatch_refusal() {
    let harness = native_harness();
    seed_tasks(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    clear_onto_another_machine(&harness, &agent);

    let start = before(&harness);
    let called = call(&harness, &agent, "fixed-refusal", (TASKS, GET_TASK));
    assert_eq!(
        called,
        (403, json!({"detail": "Invalid agent run identity"}))
    );
    assert_did(&harness, &start, &NOTHING, &[], "foreign successor");
    assert_eq!(stored_results(&harness), 0, "no stored result");
    harness.teardown();
}

/// A project named in the body is not the caller's. The task reference exists in both projects,
/// so the task the handler reads shows which project it was given.
#[test]
fn a_foreign_project_in_a_native_call_leaves_the_handler_in_the_agents_project() {
    let harness = native_harness();
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let mut body = call_body(TASKS, GET_TASK, TASK_REF);
    body["project_id"] = json!(OTHER_PROJECT);

    let start = before(&harness);
    let called = post(&harness, CALL_PATH, &agent.headers(), &body);
    assert_read(&called);
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &[run(GET_TASK, &agent.session_id)],
        "the call naming another project",
    );
    let decided: Vec<Value> = harness
        .stored_variable(&agent.session_id, NATIVE_PROJECT)
        .into_iter()
        .collect();
    assert_eq!(decided, [json!(SEED_PROJECT_ID)], "the decided project");
    let stored: Vec<(String, Option<String>)> = harness
        .query(
            "SELECT project_id::text, session_id::text FROM tool_results",
            &[],
        )
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        stored,
        [(SEED_PROJECT_ID.to_owned(), Some(agent.session_id.clone()))],
        "the stored result is the agent's"
    );
    assert_eq!(
        sessions_with_variables(&harness),
        [agent.session_id.as_str()],
        "only the agent's session has a row"
    );
    assert_eq!(
        harness.stored_variable(&agent.session_id, MARKS),
        Some(json!(1)),
        "the rule wrote once, on the agent's session"
    );
    harness.teardown();
}

fn related_memory_harness() -> GatewayHarness {
    GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                seed_project(context, OTHER_PROJECT, "fixture-other")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[&format!("{MEMORY}:{RELATED}")],
    )
}

fn assert_related_memory_dispatch_project(
    harness: &GatewayHarness,
    session: &str,
    headers: &[(&'static str, String)],
) -> (u16, Value) {
    let (status, seeded) = harness.get(&format!("/api/sessions/{session}"));
    assert_eq!(status, 200, "seeded caller: {seeded}");
    let verified_project = seeded["session"]["project_id"]
        .as_str()
        .expect("the seeded caller's project");
    assert_eq!(verified_project, SEED_PROJECT_ID);

    // The dispatch metric observes the context before the memory handler's own project check.
    let missing = uuid::Uuid::new_v4().to_string();
    let (status, answer) = post(
        harness,
        CALL_PATH,
        headers,
        &json!({
            "server_name": MEMORY,
            "tool_name": RELATED,
            "project_id": OTHER_PROJECT,
            "arguments": {"memory_id": missing},
        }),
    );
    let observed: Vec<(Option<String>, Option<String>)> = harness
        .query(
            "SELECT project_id::text, session_id::text FROM metrics_events
             WHERE event_type = 'tool_call' AND server_name = $1 AND name = $2 ORDER BY id",
            &[&MEMORY, &RELATED],
        )
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        observed,
        [(Some(verified_project.to_owned()), Some(session.to_owned()))],
        "native handler context, HTTP {status}: {answer}"
    );
    assert!(
        !harness
            .backend_log()
            .iter()
            .any(|record| { record["event"] == "internal_call" && record["tool_name"] == RELATED }),
        "the native witness must dispatch in Rust"
    );
    assert!(
        answer
            .to_string()
            .contains(&format!("Memory {missing} not found")),
        "the scoped read reached the nonexistent reference: {answer}"
    );
    (status, answer)
}

#[test]
fn related_memory_dispatch_keeps_a_session_bearers_project() {
    let harness = related_memory_harness();
    let caller = harness.session_credential(SEED_PROJECT_ID);
    let headers = [
        ("authorization", format!("Bearer {}", caller.token)),
        ("x-gobby-caller-project-id", caller.project_id.clone()),
        ("x-gobby-session-id", caller.session_id.clone()),
    ];
    let (status, answer) =
        assert_related_memory_dispatch_project(&harness, &caller.session_id, &headers);
    assert_eq!(status, 200, "related memory lookup: {answer}");
    harness.teardown();
}

#[test]
fn related_memory_dispatch_keeps_an_agent_bearers_project() {
    let harness = related_memory_harness();
    let caller = harness.agent_session(SEED_PROJECT_ID);
    let (status, answer) =
        assert_related_memory_dispatch_project(&harness, &caller.session_id, &caller.headers());
    assert_eq!(status, 200, "related memory lookup: {answer}");
    harness.teardown();
}

/// A break-glass caller has no credential the gateway could act under, so Python runs even a
/// tool compiled Native. Such a call may carry no project, and then neither side writes a
/// metrics event, so the evidence is the one run by Python behind the one answer.
#[test]
fn a_break_glass_call_of_a_native_tool_is_run_by_python_once() {
    let harness = native_harness();
    seed_tasks(&harness);
    let start = before(&harness);
    let called = post(
        &harness,
        CALL_PATH,
        &[("x-gobby-break-glass", harness.break_glass())],
        &call_body(OPS, GET_FILES, TASK),
    );
    assert_files(&called);
    assert_eq!(counts(&harness, &start.policy), NOTHING);
    assert_eq!(
        python_runs(&harness),
        start.python + 1,
        "Python ran the tool"
    );

    let agent = harness.agent_session(SEED_PROJECT_ID);
    let start = before(&harness);
    assert_files(&call(&harness, &agent, "as-an-agent", (OPS, GET_FILES)));
    assert_did(
        &harness,
        &start,
        &native_rest_policy_pass(),
        &[run(GET_FILES, &agent.session_id)],
        "an agent's call of the same tool",
    );
    harness.teardown();
}

#[test]
fn operator_mcp_scopes_a_numbered_caller_and_relays_a_call_with_a_project_header() {
    let harness = native_harness();
    seed_tasks(&harness);
    let caller = harness.agent_session(SEED_PROJECT_ID);
    harness.execute(
        "UPDATE sessions SET seq_num = 27 WHERE id = $1::text::uuid",
        &[&caller.session_id],
    );
    let session = harness.mcp_session();
    let headers = [
        (
            "authorization",
            format!("Bearer {}", harness.operator_key()),
        ),
        ("accept", "application/json, text/event-stream".to_owned()),
        ("content-type", "application/json".to_owned()),
        ("mcp-protocol-version", "2025-06-18".to_owned()),
        ("mcp-session-id", session.clone()),
        ("x-gobby-project-id", SEED_PROJECT_ID.to_owned()),
    ];
    let start = before(&harness);
    let selector = json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "call_tool", "arguments": {
            "server_name": OPS, "tool_name": GET_FILES, "session_id": "#27",
            "project_id": OTHER_PROJECT, "arguments": {"task_id": OTHER_TASK},
        }},
    });
    let (status, _, body) = harness
        .mcp_exchange("POST", &headers, Some(&selector), Duration::from_secs(30))
        .expect("numbered MCP caller receives a reply");
    let reply: Value = serde_json::from_str(
        body.lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("numbered caller tool result"),
    )
    .expect("valid SSE JSON");
    assert_eq!(
        (status, &reply["result"]["isError"]),
        (200, &json!(false)),
        "{reply}"
    );
    let runs = metrics(&harness);
    assert_eq!(runs.len(), start.metrics + 1);
    assert_eq!(
        runs[start.metrics].2.as_deref(),
        Some(caller.session_id.as_str())
    );
    assert_eq!(python_runs(&harness), start.python);

    let arguments = |project: Option<&str>| {
        json!({
            "server_name": OPS, "tool_name": GET_FILES, "project_id": project,
            "arguments": {"task_id": TASK},
        })
    };
    let unknown = harness.mcp_tool(&session, "call_tool", arguments(Some("missing-project")));
    assert_eq!(unknown["isError"], true);
    assert_eq!(
        unknown["content"][0]["text"],
        "Error: project_id 'missing-project' not found. Use a valid project UUID or name."
    );
    assert_eq!(python_runs(&harness), start.python);

    // Without a Gobby header the call names no caller and Rust answers it.
    let unbound = harness.mcp_tool(&session, "call_tool", arguments(None));
    assert_eq!(unbound["isError"], false, "{unbound}");
    assert_eq!(python_runs(&harness), start.python);

    // Python takes the project from the header, and `#1` resolves only inside a project.
    // Admission refuses an API key that carries a session header, so it has no case here.
    let numbered = json!({
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "call_tool", "arguments": {
            "server_name": OPS, "tool_name": GET_FILES, "arguments": {"task_id": TASK_REF},
        }},
    });
    let (status, _, body) = harness
        .mcp_exchange("POST", &headers, Some(&numbered), Duration::from_secs(30))
        .expect("a call with a project header receives a reply");
    let reply: Value = serde_json::from_str(
        body.lines()
            .find_map(|line| line.strip_prefix("data:").map(str::trim))
            .unwrap_or(body.trim()),
    )
    .unwrap_or_else(|error| panic!("status {status}, {error}: {body}"));
    assert_eq!(
        (status, &reply["result"]["isError"]),
        (200, &json!(false)),
        "{reply}"
    );
    assert_eq!(
        python_runs(&harness),
        start.python + 1,
        "Python must run a call that carries a project header"
    );
    harness.teardown();
}

// ---------------------------------------------------------------------------------------
// The programmatic boundary.

/// An agent's CLI-internal call of a Native tool skips the discovery rules only. An unmarked
/// call and a wrapper's call meet them, the wrapper's even when it also claims to be
/// CLI-internal, and no blocked call reaches the handler.
#[test]
fn an_agents_cli_internal_native_call_exempts_only_the_guarded_schema_gate() {
    const GATE: &str = "fixture-native-schema-gate";
    const OTHER_RULE: &str = "fixture-refuse-task";
    let harness = native_harness();
    seed_tasks(&harness);
    create_rule(
        &harness,
        GATE,
        json!({
            "event": "before_tool",
            "when": format!(
                "event.metadata.get('_cli_internal_request') is not True and \
                 tool_input.get('server_name') == '{OPS}' and \
                 '{OPS}:{GET_FILES}' not in variables.get('unlocked_tools', [])"
            ),
            "effects": [{"type": "block", "reason": "Fetch the schema first"}],
        }),
    );
    create_rule(
        &harness,
        OTHER_RULE,
        json!({
            "event": "before_tool",
            "when": format!("tool_input.get('task_id') == '{OTHER_TASK}'"),
            "effects": [{"type": "block", "reason": "Refused by the task rule"}],
        }),
    );
    let per_tool = format!("/api/mcp/{OPS}/tools/{GET_FILES}");
    for path in [CALL_PATH, per_tool.as_str()] {
        let agent = harness.agent_session(SEED_PROJECT_ID);
        let body = |task: &str| {
            if path == CALL_PATH {
                call_body(OPS, GET_FILES, task)
            } else {
                json!({"task_id": task})
            }
        };
        let internal = with(agent.headers(), "x-gobby-cli-internal", "1");
        let wrapper = |headers| with(headers, "x-gobby-mcp-wrapper-protocol-version", "1");

        let start = before(&harness);
        assert_files(&post(&harness, path, &internal, &body(TASK_REF)));
        assert_did(
            &harness,
            &start,
            &native_rest_policy_pass(),
            &[run(GET_FILES, &agent.session_id)],
            &format!("from the CLI: {path}"),
        );
        assert_eq!(
            harness.stored_variable(&agent.session_id, "unlocked_tools"),
            None,
            "the call took no schema lease: {path}"
        );

        for (case, headers, task, rule) in [
            (
                "another rule's task",
                internal.clone(),
                OTHER_TASK,
                OTHER_RULE,
            ),
            ("unmarked", agent.headers(), TASK_REF, GATE),
            ("from a wrapper", wrapper(agent.headers()), TASK_REF, GATE),
            (
                "from a wrapper as the CLI",
                wrapper(internal),
                TASK_REF,
                GATE,
            ),
        ] {
            let start = before(&harness);
            assert_blocked(&post(&harness, path, &headers, &body(task)), rule);
            assert_did(
                &harness,
                &start,
                &native_rest_policy_pass(),
                &[],
                &format!("{case}: {path}"),
            );
        }
    }
    harness.teardown();
}

#[test]
fn a_native_hook_ignores_client_supplied_origin_metadata() {
    const RULE: &str = "fixture-external-tool-deny";
    const EXPLANATION: &str = "Fixture external tool denied";
    let harness = native_harness();
    let checkout = tempfile::tempdir().expect("fixture checkout");
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let external = format!("external-{}", agent.session_id);
    create_rule(
        &harness,
        RULE,
        json!({
            "event": "before_tool",
            "when": "event.metadata.get('_cli_internal_request') is not True and event.data.get('tool_name') == 'Bash'",
            "effects": [{"type": "block", "reason": EXPLANATION}],
        }),
    );
    let header = format!("Rule enforced by Gobby: [{RULE}]");
    let deny_reason = |label: &str, metadata: Value| {
        let body = crate::hooks_ingress::delivery(
            "codex",
            "PreToolUse",
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": external,
                "cwd": checkout.path(),
                "machine_id": crate::common::gw2_harness::SEED_MACHINE_ID,
                "turn_id": "fixture-external-turn",
                "tool_name": "Bash",
                "tool_input": {"command": "echo fixture"},
                "tool_use_id": format!("fixture-{label}"),
                "metadata": metadata,
            }),
        );
        let (status, reply) = post(
            &harness,
            "/api/hooks/execute",
            &[
                (
                    "x-gobby-envelope-id",
                    format!("n-1767225600000-fixture-{label}"),
                ),
                ("x-gobby-break-glass", harness.break_glass()),
            ],
            &body,
        );
        assert_eq!(
            (status, &reply["decision"]),
            (200, &json!("block")),
            "{label}: {reply}"
        );
        let reason = reply["reason"].as_str().expect("block has a reason");
        assert!(reason.starts_with(&header), "{label}: {reason}");
        reason.to_owned()
    };
    let ordinary = deny_reason("ordinary", json!({}));
    assert_eq!(ordinary, format!("{header}\n{EXPLANATION}"));
    let repeated = deny_reason("ordinary-repeat", json!({}));
    assert_ne!(repeated, ordinary);
    let marked = deny_reason("client-marked", json!({"_cli_internal_request": true}));
    assert_eq!(marked, repeated);
    harness.teardown();
}

// ---------------------------------------------------------------------------------------
// A policy write that lands after its call was answered.

/// On the Native MCP mount, the Proxy hooks worker records the failure after the gateway
/// deadline. The handler stays idle at the deadline and after the held write is released.
#[test]
fn a_proxy_hooks_pass_held_past_the_deadline_records_one_failure_without_native_dispatch() {
    let harness = gateway_harness(true);
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let session = agent.session_id.as_str();
    let leases = json!(["fixture-other:leased_tool"]);
    let variables = json!({"unlocked_tools": leases}).to_string();
    harness.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&session, &variables],
    );
    let row = || -> (Value, String) {
        let rows = harness.query(
            "SELECT variables::text, updated_at::text FROM session_variables
             WHERE session_id = $1::text::uuid",
            &[&session],
        );
        let variables = serde_json::from_str(rows[0].get(0)).expect("the variables are JSON");
        (variables, rows[0].get(1))
    };
    // Using the task UUID leaves the counting rule unmatched on this first call.
    let headers = with(agent.headers(), "x-gobby-call-id", "settling");
    assert_files(&post(
        &harness,
        CALL_PATH,
        &headers,
        &call_body(OPS, GET_FILES, TASK),
    ));
    let settled = row();

    let mut connection = harness.connect();
    let mut holder = connection.transaction().expect("begin the holder");
    holder
        .query_one(
            "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE",
            &[&session],
        )
        .expect("lock the session's variable row");
    let holder_pid = backend_pid(&mut holder);

    let start = before_with_hits(&harness, None);
    let sent = Instant::now();
    let (blocked, answered) = std::thread::scope(|scope| {
        let called = scope.spawn(|| call(&harness, &agent, "held-write", (TASKS, GET_TASK)));
        let blocked = poll_fixture(sent + INVOKE_DEADLINE, || {
            let waiting = blocked_by(&harness, holder_pid);
            assert!(
                !called.is_finished() || !waiting.is_empty(),
                "the call ended before its write waited"
            );
            (!waiting.is_empty()).then_some(waiting)
        })
        .expect("the held write starts waiting before the deadline");
        (blocked, called.join().expect("the held call answers"))
    });
    let waited = sent.elapsed();
    assert_eq!(
        answered,
        (
            200,
            json!({"success": false, "error": "policy evaluation unavailable"})
        ),
        "the call answers at the gateway's deadline"
    );
    assert!(
        waited >= PREFLIGHT_TIMEOUT,
        "the call answered after {waited:?}, before the deadline"
    );
    // The native REST caller is resolved in the hub. Only its before-tool op visits Python.
    let held = NOTHING.with_policy_passes(1);
    assert_did(&harness, &start, &held, &[], "at the deadline");
    assert!(
        events(&harness, &start.policy, "op_reply").is_empty(),
        "the op has not answered"
    );

    // The op was invoked after the call was sent, so its own deadline is no earlier than this.
    let deadline = sent + INVOKE_DEADLINE;
    let recording = poll_fixture(deadline, || {
        let waiting = blocked_by(&harness, holder_pid);
        (!waiting.is_empty() && waiting != blocked).then_some(waiting)
    })
    .expect("no write followed the one the evaluation gave up");
    assert_eq!(recording.len(), 1, "one write waits: {recording:?}");
    assert!(events(&harness, &start.policy, "op_reply").is_empty());
    assert_eq!(row(), settled, "neither write is committed");

    holder.rollback().expect("release the row");
    poll_fixture(deadline, || {
        (!events(&harness, &start.policy, "op_reply").is_empty()).then_some(())
    })
    .expect("the worker never finished the released op");
    let released = row();
    let errors = released.0[OPEN_ERRORS]
        .as_array()
        .expect("recorded failures");
    assert_eq!(errors.len(), 1, "the released op recorded one failed call");
    assert_eq!(errors[0]["tool"], json!(format!("{TASKS}/{GET_TASK}")));
    assert_eq!(errors[0]["count"], json!(1));
    assert!(
        errors[0]["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("Workflow evaluation failed: "))
    );
    assert_ne!(released.1, settled.1, "the write moved the row's timestamp");
    let mut expected = settled.0;
    expected[OPEN_ERRORS] = released.0[OPEN_ERRORS].clone();
    assert_eq!(
        released.0, expected,
        "the failure record is the row's only change"
    );
    assert_eq!(released.0["unlocked_tools"], leases);
    assert_did(&harness, &start, &held, &[], "after the release");

    // A whole later call, in a session of its own, gives a late dispatch of the first one time
    // to show.
    let other = harness.agent_session(SEED_PROJECT_ID);
    assert_read(&call(&harness, &other, "after-release", (TASKS, GET_TASK)));
    assert_eq!(
        metrics(&harness)[start.metrics..],
        [run(GET_TASK, &other.session_id)],
        "the later call is the only Native dispatch"
    );
    assert_eq!(
        python_runs(&harness),
        start.python,
        "Python ran neither tool"
    );
    harness.teardown();
}

// ---------------------------------------------------------------------------------------
// The recorded calls of a Native tool.

/// The recordings whose call is [`GET_TASK`]'s, with Python's answers.
const RECORDED_CALL: &str = include_str!("../../../tests/contracts/v3/gateway_call_native_ok.json");
const RECORDED_REST: &str = include_str!("../../../tests/contracts/v3/gateway_rest_native_ok.json");
const RECORDED_MCP: &str =
    include_str!("../../../tests/contracts/v3/gateway_mcp_call_native_ok.json");

/// Each recorded [`GET_TASK`] call answers Python's recording with the tool Native. The two REST
/// recordings are sent under an agent's token. `/mcp` refuses one, so its recording is sent
/// under the operator's key and names the agent's session, as it was recorded.
#[test]
fn the_recorded_calls_of_a_native_tool_replay_with_one_native_dispatch_each() {
    let recording = |text: &str| -> Value { serde_json::from_str(text).expect("a recording") };
    let harness = native_harness();
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let runs = [run(GET_TASK, &agent.session_id)];

    // The three recordings share one seed, the task an agent creates through Python.
    let seed = recording(RECORDED_CALL)["seed"][2]["http"].clone();
    for other in [RECORDED_REST, RECORDED_MCP] {
        assert_eq!(recording(other)["seed"][2]["http"], seed);
    }
    let path = seed["path"].as_str().expect("the seed's path");
    let (status, created) = post(&harness, path, &agent.headers(), &seed["body"]);
    assert_eq!(
        (status, &created["success"]),
        (200, &json!(true)),
        "{created}"
    );
    let rows = harness.query("SELECT id::text FROM tasks", &[]);
    assert_eq!(rows.len(), 1, "the seed created one task");
    let task: String = rows[0].get(0);

    let mut created_at = String::new();
    for text in [RECORDED_CALL, RECORDED_REST] {
        let case = recording(text);
        let path = case["request"]["path"].as_str().expect("the case's path");
        let start = before(&harness);
        let (status, answer) = post(&harness, path, &agent.headers(), &case["request"]["body"]);
        // The recording masks the id and the two equal timestamps, and nothing else.
        let mut expected = case["response"]["body"].clone();
        created_at = answer["result"]["created_at"]
            .as_str()
            .unwrap_or_else(|| panic!("{path} answered {answer}"))
            .to_owned();
        expected["result"]["id"] = json!(task);
        expected["result"]["created_at"] = json!(created_at);
        expected["result"]["updated_at"] = json!(created_at);
        assert_eq!(
            (json!(status), &answer),
            (case["response"]["status"].clone(), &expected),
            "{path}"
        );
        assert_did(&harness, &start, &native_rest_policy_pass(), &runs, path);
    }

    let case = recording(RECORDED_MCP);
    let mut arguments = case["invocation"]["arguments"].clone();
    arguments["session_id"] = json!(agent.session_id);
    arguments["project_id"] = json!(SEED_PROJECT_ID);
    let mut expected = case["response"]["result"].clone();
    let mut text = expected["content"][0]["text"]
        .as_str()
        .expect("the recorded text")
        .to_owned();
    for value in [&task, &created_at, &created_at] {
        text = text.replacen("@pattern@", value, 1);
    }
    expected["content"][0]["text"] = json!(text);
    let mcp = harness.mcp_session();
    let start = before(&harness);
    assert_eq!(harness.mcp_tool(&mcp, "call_tool", arguments), expected);
    assert_eq!(
        metrics(&harness)[start.metrics..],
        runs,
        "the Native dispatches through /mcp"
    );
    assert_eq!(
        (
            python_runs(&harness),
            native_pass_delta(&harness, &start),
            events(&harness, &start.policy, "call_request").len(),
        ),
        (start.python, 1, 0),
        "one decision, and nothing dispatched by Python"
    );
    harness.teardown();
}

const WORKER_ONLY_SERVER: &str = "fixture-probes";
const WORKER_ONLY_TOOL: &str = "daemon_execution_probe";
const MIXED_SERVER: &str = "gobby-agents";
const MIXED_WORKER_TOOL: &str = "fixture_worker_probe";
const MIXED_NATIVE_TOOL: &str = "evaluate_spawn";
const EXTERNAL_SERVER: &str = crate::common::gw2_harness::RECORDING_SERVER;

fn ownership_harness() -> GatewayHarness {
    GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                crate::mcp_gw2_stdio::configure_proxy_hooks(context.home)?;
                let path = context.home.join("bootstrap.yaml");
                let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
                let mut bootstrap: Value =
                    serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
                bootstrap["front_door"]["routes"]["mcp-registry"] = json!("native");
                std::fs::write(path, bootstrap.to_string()).map_err(|error| error.to_string())?;
                seed_project(context, OTHER_PROJECT, "fixture-other")?;
                seed_recording_server(context)?;
                seed_recording_template(context)
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[NATIVE_EXTERNAL_FIXTURE, "gobby-agents:evaluate_spawn"],
    )
}

fn assert_listed_once(rows: &Value, name: &str) {
    let rows = rows.as_array().expect("an inventory array");
    assert_eq!(
        rows.iter().filter(|row| row["name"] == name).count(),
        1,
        "expected {name} once in {rows:?}"
    );
}

#[test]
fn worker_owned_tools_are_called_with_native_external_enabled() {
    let harness = ownership_harness();
    let agent = harness.agent_session(SEED_PROJECT_ID);
    for (server, tool, owner) in [
        (WORKER_ONLY_SERVER, WORKER_ONLY_TOOL, WORKER_ONLY_SERVER),
        (MIXED_SERVER, MIXED_WORKER_TOOL, MIXED_SERVER),
        ("gobby-agent", MIXED_WORKER_TOOL, MIXED_SERVER),
    ] {
        let before = mark(&harness);
        let (status, reply) = post(
            &harness,
            CALL_PATH,
            &agent.headers(),
            &json!({"server_name": server, "tool_name": tool, "arguments": {}}),
        );
        assert_eq!(status, 200, "{server}:{tool} answered {reply}");
        assert_eq!(reply["success"], true, "{server}:{tool} answered {reply}");
        let result = &reply["result"];
        let probe = result
            .get("structuredContent")
            .cloned()
            .or_else(|| {
                result["content"][0]["text"]
                    .as_str()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
            })
            .unwrap_or_else(|| result.clone());
        assert_eq!(
            probe["caller_bound"], true,
            "the worker saw the bound caller: {reply}"
        );
        let hits = events(&harness, &before, "ownership_probe");
        assert_eq!(
            hits,
            [json!({"event": "ownership_probe", "server_name": owner, "tool_name": tool})],
            "expected one worker dispatch for {server}:{tool}: {hits:?}"
        );
    }
    let before_unknown = stored_state(&harness);
    let (status, unknown) = post(
        &harness,
        CALL_PATH,
        &agent.headers(),
        &json!({"server_name": "corpus-unknown", "tool_name": "echo", "arguments": {"text": "hello"}}),
    );
    assert_eq!(status, 200);
    assert_eq!(
        unknown,
        json!({"success": false, "error": "Unknown MCP server: 'corpus-unknown'"})
    );
    assert_eq!(stored_state(&harness), before_unknown);
    harness.teardown();
}

#[test]
fn worker_inventory_preserves_scoped_native_external_dispatch() {
    let harness = ownership_harness();
    assert_eq!(
        harness.execute(
            "UPDATE mcp_servers SET project_id = $1::text::uuid WHERE name = $2",
            &[&SEED_PROJECT_ID, &EXTERNAL_SERVER],
        ),
        1,
    );
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let foreign = harness.agent_session(OTHER_PROJECT);
    let before = mark(&harness);
    let external_calls = harness.recorded_calls().len();
    let (status, refused) = call_recording(&harness, &foreign, "foreign", "must not dispatch");
    assert_eq!(status, 200);
    assert_eq!(
        refused,
        json!({"success": false, "error": format!("Unknown MCP server: '{EXTERNAL_SERVER}'")})
    );
    assert_eq!(harness.recorded_calls().len(), external_calls);
    assert_completed(
        &call_recording(&harness, &agent, "owned", "external control"),
        "external control",
    );
    assert_eq!(harness.recorded_calls().len(), external_calls + 1);
    assert!(events(&harness, &before, "dispatch").is_empty());
    harness.teardown();
}

#[test]
fn worker_owned_servers_are_listed_with_native_external_enabled() {
    let harness = ownership_harness();
    let (status, reply) = harness.get("/api/mcp/servers");
    assert_eq!(status, 200, "server listing answered {reply}");
    for name in [WORKER_ONLY_SERVER, MIXED_SERVER, EXTERNAL_SERVER] {
        assert_listed_once(&reply["servers"], name);
    }
    harness.teardown();
}

#[test]
fn worker_owned_tools_are_listed_with_native_external_enabled() {
    let harness = ownership_harness();
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let mcp = harness.mcp_session();
    let (status, passive) = harness.get("/api/mcp/tools");
    assert_eq!(status, 200, "{passive}");
    assert_eq!(passive["success"], true, "{passive}");
    for (server, expected) in [
        (WORKER_ONLY_SERVER, &[WORKER_ONLY_TOOL][..]),
        (MIXED_SERVER, &[MIXED_WORKER_TOOL, MIXED_NATIVE_TOOL][..]),
    ] {
        let (status, reply) = harness.get(&format!("/api/mcp/{server}/tools"));
        assert_eq!(status, 200, "tool listing for {server} answered {reply}");
        assert_eq!(reply["success"], true, "{reply}");
        let (status, filtered) = harness.get(&format!("/api/mcp/tools?server_filter={server}"));
        assert_eq!(status, 200, "{filtered}");
        assert_eq!(filtered["success"], true, "{filtered}");
        let wrapped = harness.mcp_tool(
            &mcp,
            "list_tools",
            json!({"server_name": server, "session_id": agent.session_id}),
        );
        let wrapped = ownership_payload(&wrapped);
        assert_eq!(wrapped["success"], true, "{wrapped}");
        for name in expected {
            assert_listed_once(&reply["tools"], name);
            assert_listed_once(&passive["tools"][server], name);
            assert_listed_once(&filtered["tools"][server], name);
            assert_listed_once(&wrapped["tools"], name);
        }
    }
    harness.teardown();
}

#[test]
fn worker_owned_schemas_are_described_with_native_external_enabled() {
    let harness = ownership_harness();
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let mcp = harness.mcp_session();
    for (server, tool) in [
        (WORKER_ONLY_SERVER, WORKER_ONLY_TOOL),
        (MIXED_SERVER, MIXED_WORKER_TOOL),
        (MIXED_SERVER, MIXED_NATIVE_TOOL),
    ] {
        let (status, reply) = post(
            &harness,
            "/api/mcp/tools/schema",
            &agent.headers(),
            &json!({"server_name": server, "tool_name": tool}),
        );
        assert_eq!(status, 200, "schema for {server}:{tool} answered {reply}");
        assert_eq!(reply["success"], true, "{reply}");
        let schema = reply.get("tool").unwrap_or(&reply);
        assert_eq!(schema["name"], tool, "{reply}");
        assert_eq!(schema["inputSchema"]["type"], "object", "{reply}");
        assert!(
            schema.get("_gobby_registration_position").is_none(),
            "{reply}"
        );
        let wrapped = harness.mcp_tool(
            &mcp,
            "get_tool_schema",
            json!({"server_name": server, "tool_name": tool, "session_id": agent.session_id}),
        );
        let wrapped = ownership_payload(&wrapped);
        assert_eq!(wrapped["success"], true, "{wrapped}");
        assert_eq!(wrapped["tool"]["name"], tool, "{wrapped}");
        assert!(
            wrapped["tool"]
                .get("_gobby_registration_position")
                .is_none(),
            "{wrapped}"
        );
        assert_eq!(
            wrapped["tool"]["inputSchema"]["type"], "object",
            "{wrapped}"
        );
    }
    harness.teardown();
}

fn ownership_payload(result: &Value) -> Value {
    result.get("structuredContent").cloned().unwrap_or_else(|| {
        serde_json::from_str(result["content"][0]["text"].as_str().expect("wrapper text"))
            .expect("wrapper payload")
    })
}
