//! One database across a change of the Memory backend: Python, the default, Python again.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    RECORDS, STATS, operator, ran_in_python, seed_applied_config, start_memory_serve,
    wait_for_memory_admission, write_fixture_route,
};
use crate::common::gw2_harness::{AgentSession, GatewayHarness, SEED_PROJECT_ID};
use crate::mcp_gw2_agent::{CALL_PATH, post};

const CREATE: &str = "create_memory";
const GET: &str = "get_memory";
const WRITER: &str = "fixture-backend-change-writer";
/// The fields a `get_memory` call itself changes.
const CHANGED_BY_READS: [&str; 2] = ["access_count", "last_accessed_at"];
/// The state of the vector and graph projections, which background work moves at any time.
const PROJECTION_STATE: [&str; 4] = [
    "graph_attempts",
    "graph_processed",
    "graph_status",
    "vector_needs_reindex",
];

/// Installs the writer's definition through the definition route and answers its id.
pub(super) fn install_writer(daemon: &GatewayHarness) -> String {
    let (status, body) = daemon.request(
        "POST",
        "/api/agents/definitions",
        operator(daemon),
        json!({
            "name": WRITER,
            "prompts": {"agent": "Synthetic memory writer."},
            "workflows": {"rule_selectors": {}},
        }),
    );
    assert_eq!(status, 200, "install the writer definition: {body}");
    body["definition"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the installed definition has no id: {body}"))
        .to_owned()
}

/// A spawned agent that runs the installed definition, which a native write resolves.
pub(super) fn writer(daemon: &GatewayHarness, definition: &str) -> AgentSession {
    let agent = daemon.agent_session(SEED_PROJECT_ID);
    daemon.execute(
        "UPDATE agent_runs SET agent_name = $2 WHERE id = $1::text::uuid",
        &[&agent.run_id, &WRITER],
    );
    bind_definition(daemon, &agent.session_id, definition);
    agent
}

/// The binding a session start records for the definition the session runs.
fn bind_definition(daemon: &GatewayHarness, session: &str, definition: &str) {
    daemon.execute(
        "INSERT INTO session_agent_definition_bindings
             (session_id, session_project_id, definition_id)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
        &[&session, &SEED_PROJECT_ID, &definition],
    );
}

/// Whether Python ran the tool, or answered the path, after the first `seen` log entries.
fn python_ran(daemon: &GatewayHarness, seen: usize, tool: &str) -> bool {
    daemon.backend_log().iter().skip(seen).any(|event| {
        event["event"] == "internal_call"
            && event["server_name"] == RECORDS
            && event["tool_name"] == tool
    })
}

fn python_served(daemon: &GatewayHarness, seen: usize, path: &str) -> bool {
    daemon
        .backend_log()
        .iter()
        .skip(seen)
        .any(|event| event["event"] == "request" && event["path"] == path)
}

fn invoke(daemon: &GatewayHarness, agent: &AgentSession, tool: &str, arguments: Value) -> Value {
    let (status, body) = post(
        daemon,
        CALL_PATH,
        &agent.headers(),
        &json!({"server_name": RECORDS, "tool_name": tool, "arguments": arguments}),
    );
    assert_eq!(status, 200, "{tool}: {body}");
    body
}

/// One create under the agent's token. Answers the stored row's id after checking that the
/// expected backend wrote it and that it names `session` as its source.
pub(super) fn create(
    daemon: &GatewayHarness,
    agent: &AgentSession,
    session: &str,
    content: &str,
    in_python: bool,
) -> String {
    let seen = daemon.backend_log().len();
    let body = invoke(
        daemon,
        agent,
        CREATE,
        json!({"content": content, "rationale": "Synthetic row for the change of backend"}),
    );
    assert_eq!(python_ran(daemon, seen, CREATE), in_python, "{body}");
    let rows = daemon.query(
        "SELECT id::text, project_id::text, source_session_id::text
         FROM memories WHERE content = $1",
        &[&content],
    );
    assert_eq!(rows.len(), 1, "one row holds {content:?}: {body}");
    assert_eq!(rows[0].get::<_, String>(1), SEED_PROJECT_ID);
    assert_eq!(
        rows[0].get::<_, Option<String>>(2).as_deref(),
        Some(session),
        "{body}"
    );
    rows[0].get(0)
}

/// The whole memory as the HTTP route and `get_memory` return it, without the fields a read
/// changes, after checking which backend answered.
pub(super) fn read(
    daemon: &GatewayHarness,
    agent: &AgentSession,
    memory: &str,
    in_python: bool,
) -> [Value; 2] {
    let seen = daemon.backend_log().len();
    let path = format!("/api/memories/{memory}");
    let (status, http) = daemon.get(&path);
    assert_eq!(status, 200, "{path}: {http}");
    assert_eq!(python_served(daemon, seen, &path), in_python, "{path}");
    let reply = invoke(daemon, agent, GET, json!({"memory_id": memory}));
    assert_eq!(python_ran(daemon, seen, GET), in_python, "{reply}");
    [http, reply["result"]["memory"].clone()].map(|mut record| {
        let fields = record
            .as_object_mut()
            .unwrap_or_else(|| panic!("no memory {memory} in {reply}"));
        for field in CHANGED_BY_READS.into_iter().chain(PROJECTION_STATE) {
            fields.remove(field);
        }
        record
    })
}

fn restart_on(daemon: &mut GatewayHarness, backend: Option<&str>) {
    write_fixture_route(&daemon.gobby_home(), "memory", backend).expect("write the Memory route");
    daemon.restart();
    wait_for_memory_admission(daemon);
}

/// The successor's session and its run name each other, as the product's own routes read them.
fn assert_successor(daemon: &GatewayHarness, agent: &AgentSession, successor: &str) {
    let (status, body) = daemon.get(&format!("/api/sessions/{successor}"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["session"]["id"], successor, "{body}");
    assert_eq!(body["session"]["project_id"], SEED_PROJECT_ID, "{body}");
    assert_eq!(body["session"]["agent_run_id"], agent.run_id, "{body}");
    let (status, body) = daemon.get(&format!("/api/agents/runs/{}", agent.run_id));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["run"]["child_session_id"], successor, "{body}");
}

/// The names under `field` in a discovery answer.
fn names(answer: &Value, field: &str) -> BTreeSet<String> {
    answer["structuredContent"][field]
        .as_array()
        .unwrap_or_else(|| panic!("no {field} in {answer}"))
        .iter()
        .map(|entry| {
            entry["name"]
                .as_str()
                .unwrap_or_else(|| panic!("no name in {entry}"))
                .to_owned()
        })
        .collect()
}

/// Every server and its tools, as an agent discovers them over `/mcp`.
fn discover(daemon: &GatewayHarness) -> BTreeMap<String, BTreeSet<String>> {
    let mcp = daemon.mcp_session();
    names(
        &daemon.mcp_tool(&mcp, "list_mcp_servers", json!({})),
        "servers",
    )
    .into_iter()
    .map(|server| {
        let listed = daemon.mcp_tool(&mcp, "list_tools", json!({"server_name": server}));
        let tools = names(&listed, "tools");
        (server, tools)
    })
    .collect()
}

/// Native Memory hides no server and no tool, and Python still serves its own.
#[test]
fn native_memory_leaves_every_other_server_reachable() {
    const HUB: &str = "gobby-hub";
    const WORKTREES: &str = "gobby-worktrees";
    let mut daemon = start_memory_serve(
        false,
        &["gobby-hub:list_cross_project_tasks"],
        seed_applied_config,
    );
    let in_python = discover(&daemon);
    // Both lists pass the same gateway, so a server missing in both would compare equal.
    let missing: Vec<_> = [
        RECORDS,
        HUB,
        WORKTREES,
        "gobby-skills",
        "gobby-workspaces",
        "gobby-clones",
        "gobby-cron",
        "gobby-decisions",
    ]
    .into_iter()
    .filter(|server| in_python.get(*server).is_none_or(BTreeSet::is_empty))
    .collect();
    assert!(missing.is_empty(), "{missing:?} in {in_python:?}");

    restart_on(&mut daemon, None);
    assert_eq!(discover(&daemon), in_python);

    let agent = daemon.agent_session(SEED_PROJECT_ID);
    let mcp = daemon.mcp_session();
    // A server without a native tool, a Python tool beside a native one, and Memory itself.
    for (server, tool, python) in [
        (WORKTREES, "list_worktrees", true),
        (HUB, "list_all_projects", true),
        (RECORDS, STATS, false),
    ] {
        let reply = daemon.mcp_tool(
            &mcp,
            "call_tool",
            json!({
                "server_name": server,
                "tool_name": tool,
                "arguments": {},
                "session_id": agent.session_id,
            }),
        );
        assert_eq!(reply["isError"], false, "{server}:{tool}: {reply}");
        // A refusal is also answered without `isError`, as text with `"success": false`.
        let text = reply["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .replace(' ', "");
        assert!(
            !text.is_empty() && !text.contains(r#""success":false"#),
            "{server}:{tool}: {reply}"
        );
        assert_eq!(
            ran_in_python(&daemon, server, tool),
            python,
            "{server}:{tool}: {reply}"
        );
    }
    daemon.teardown();
}

#[test]
fn memory_rows_survive_the_change_of_backend_both_ways() {
    let mut daemon = start_memory_serve(false, &[], seed_applied_config);
    let definition = install_writer(&daemon);
    let suffix = Uuid::new_v4();

    // Python writes.
    let first = writer(&daemon, &definition);
    let content = format!("Written by Python before the change {suffix}");
    let from_python = create(&daemon, &first, &first.session_id, &content, true);
    let before = read(&daemon, &first, &from_python, true);
    assert_eq!(before[0]["content"], content, "{}", before[0]);

    // Without a route the default backend serves the same row, over HTTP and as a tool.
    restart_on(&mut daemon, None);
    let agent = writer(&daemon, &definition);
    assert_eq!(read(&daemon, &agent, &from_python, false), before);

    // Rust writes, before and after the agent's `/clear`.
    let content = format!("Written by Rust after the change {suffix}");
    let from_rust = create(&daemon, &agent, &agent.session_id, &content, false);
    let successor = daemon.clear(&agent);
    bind_definition(&daemon, &successor, &definition);
    assert_successor(&daemon, &agent, &successor);
    let content = format!("Written by Rust under a cleared token {suffix}");
    let after_clear = create(&daemon, &agent, &successor, &content, false);

    let memories = [from_python, from_rust, after_clear];
    let native = memories
        .each_ref()
        .map(|memory| read(&daemon, &agent, memory, false));

    // Python reads every row back as Rust returned it.
    restart_on(&mut daemon, Some("proxy"));
    let reader = writer(&daemon, &definition);
    let python = memories
        .each_ref()
        .map(|memory| read(&daemon, &reader, memory, true));
    assert_eq!(python, native);
    daemon.teardown();
}
