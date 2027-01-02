#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request};
use gobby_core::admission::{AgentClaims, Caller, InternalCall, OutboundRequest};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::{InternalCaller, VerifiedCredential};
use gobby_daemon::mcp::authority::{DaemonOwnedAuthority, machine_owner};
use gobby_daemon::mcp::compat_client::COMPAT_CALL_PATH;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_MACHINE_ID, SEED_PROJECT_ID,
    seed_echo_server, seed_session, seed_session_from,
};
use crate::mcp_gw2_agent::{large_payload, stored_results};

#[path = "mcp_gw2_harness_sessions.rs"]
mod sessions;

/// The caller's own session, on the seed's machine and project.
const OWN_SESSION: &str = "4a000000-0000-4000-8000-0000000000a1";
/// A pipeline-source session, for which Python's direct dispatch builds the after event.
const PIPELINE_SESSION: &str = "4a000000-0000-4000-8000-0000000000c3";
/// A second user and a machine that user owns.
const OTHER_USER: &str = "4b000000-0000-4000-8000-0000000000d4";
const OTHER_MACHINE: &str = "4b000000-0000-4000-8000-0000000000e5";
/// A machine with no row.
const UNKNOWN_MACHINE: &str = "4b000000-0000-4000-8000-000000000a07";
/// A second project row, named explicitly by a call.
const OTHER_PROJECT: &str = "4c000000-0000-4000-8000-0000000000b8";
/// The synthetic probe registry the policy probe bootstrap provides.
const PROBES: &str = "fixture-probes";
/// The server whose output is repaired, and the template that switches its repair on.
const REPAIRED: &str = "fixture-repaired";
const REPAIR_TEMPLATE: &str = "4d000000-0000-4000-8000-0000000000c9";
/// A session id no row carries.
const UNKNOWN_SESSION: &str = "4a000000-0000-4000-8000-0000000000f0";
/// The payload whose decided allow the bootstrap holds until the test replaces the worker.
const HOLD_PAYLOAD: &str = "hold the op until the worker is replaced";

/// The fixture server is connected while the harness starts, so the listing measures the
/// listing and not a cold child spawn. The lazy first-request spawn stays covered by
/// `a_proxied_fixture_call_on_the_native_mount_runs_one_native_pass_and_no_python_pass`, whose
/// first `/mcp` `list_tools` connects the seeded row.
#[test]
fn lists_tools_from_a_seeded_stdio_server() {
    let harness = GatewayHarness::start(HarnessOptions {
        native_mount: true,
        connect_fixture: true,
        ..HarnessOptions::default()
    });
    let (status, servers) = harness.get("/api/mcp/servers");
    assert_eq!(status, 200, "server listing returned {servers}");
    let fixture = servers["servers"]
        .as_array()
        .expect("server list")
        .iter()
        .find(|server| server["name"] == "fixture-echo")
        .unwrap_or_else(|| panic!("no fixture server in {servers}"));
    assert_eq!(
        fixture["connected"], true,
        "the harness returned before the fixture server connected: {fixture}"
    );
    let (status, body) = harness.get("/api/mcp/fixture-echo/tools");

    assert_eq!(status, 200, "fixture tools request returned {body}");
    assert_eq!(body["success"], true, "fixture tool listing failed: {body}");
    let mut names: Vec<_> = body["tools"]
        .as_array()
        .expect("fixture tool list")
        .iter()
        .map(|tool| tool["name"].as_str().expect("fixture tool name"))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["echo_payload", "fail_when", "repeat_payload"]);
    harness.teardown();
}

/// A native-mount harness whose worker records every policy op and before-tool pass, with
/// the caller's own session seeded.
fn native_harness() -> GatewayHarness {
    GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            seed_session(context, OWN_SESSION, SEED_MACHINE_ID, SEED_PROJECT_ID)
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        connect_fixture: false,
    })
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The before ops recorded since `from`, as `(resolve, server, tool)`.
fn before_ops(log: &[Value], from: usize) -> Vec<(Value, String, String)> {
    log[from..]
        .iter()
        .filter(|record| record["event"] == "op" && record["phase"] == "before")
        .map(|record| {
            (
                record["resolve"].clone(),
                record["server_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                record["tool_name"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// The before-tool passes since `from` that ran outside the op, as the endpoint's would.
fn passes_outside_the_op(log: &[Value], from: usize) -> usize {
    log[from..]
        .iter()
        .filter(|record| record["event"] == "pass" && record["in_op"] != true)
        .count()
}

/// The gateway decides and sends the call itself: the counting rule runs in one pass, and the
/// worker's log holds no before op, no pass and no dispatch.
#[test]
fn a_proxied_fixture_call_on_the_native_mount_runs_one_native_pass_and_no_python_pass() {
    let harness = native_harness();
    let mcp = harness.mcp_session();
    create_rule(
        &harness,
        "fixture-count-echo",
        json!({
            "event": "before_tool",
            "when": "(event.data.get('tool_input') or {}).get('tool_name') == 'echo_payload'",
            "effects": [{
                "type": "set_variable",
                "variable": "fixture_echo_passes",
                "value": "variables.get('fixture_echo_passes', 0) + 1",
            }],
        }),
    );

    let listed = harness.mcp_tool(&mcp, "list_tools", json!({"server_name": "fixture-echo"}));
    assert!(
        text(&listed).contains("echo_payload"),
        "the fixture lists through /mcp: {listed}"
    );
    // The caller names its session and that session's project, as both stdio clients do. Without
    // either one this mount refuses the request, and the Python mount answers it. The follow-up
    // child of #27779 keeps those requests as cases of their own.
    let headers = [
        (
            "authorization",
            format!("Bearer {}", harness.operator_key()),
        ),
        ("accept", "application/json, text/event-stream".to_owned()),
        ("content-type", "application/json".to_owned()),
        ("mcp-protocol-version", "2025-06-18".to_owned()),
        ("mcp-session-id", mcp.clone()),
        ("x-gobby-project-id", SEED_PROJECT_ID.to_owned()),
    ];
    let request = json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "get_tool_schema", "arguments": {
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "session_id": OWN_SESSION,
        }},
    });
    let (status, _, body) = harness
        .mcp_exchange("POST", &headers, Some(&request), Duration::from_secs(30))
        .expect("the schema request receives a reply");
    let schema: Value = serde_json::from_str(
        body.lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("schema result"),
    )
    .expect("valid SSE JSON");
    assert_eq!(
        (status, &schema["result"]["isError"]),
        (200, &json!(false)),
        "the schema request answered {schema}"
    );
    assert!(
        text(&schema["result"]).contains("payload"),
        "the fixture gives its schema through /mcp: {schema}"
    );

    let mark = harness.policy_log().len();
    let called = harness.mcp_tool(
        &mcp,
        "call_tool",
        json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "arguments": {"payload": "through the endpoint"},
            "session_id": OWN_SESSION,
        }),
    );
    assert_eq!(
        called["isError"], false,
        "the proxied call answered {called}"
    );
    assert!(
        text(&called).contains("through the endpoint"),
        "the proxied call answered {called}"
    );
    let log = harness.policy_log();
    assert!(
        before_ops(&log, mark).is_empty(),
        "no before op for the proxied call: {log:?}"
    );
    assert_eq!(
        passes_outside_the_op(&log, mark),
        0,
        "the endpoint runs no pass: {log:?}"
    );
    assert!(
        events(&log, mark, "endpoint_project").is_empty()
            && events(&log, mark, "dispatch").is_empty(),
        "nothing reached the endpoint or Python's client manager: {log:?}"
    );
    assert_eq!(
        session_variable(&harness, OWN_SESSION, "fixture_echo_passes"),
        "1",
        "one policy pass for the proxied call"
    );
    harness.teardown();
}

/// The daemon's own `/mcp` binding completes a call through the worker: after the call is
/// answered, its op runs once, in the after phase only.
#[test]
fn a_call_on_the_native_mount_runs_its_after_op_through_the_daemon_binding() {
    let harness = native_harness();
    let mcp = harness.mcp_session();
    let mark = harness.policy_log().len();
    let called = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "arguments": {"payload": "completed by the daemon"},
            "session_id": OWN_SESSION,
        }),
    );
    assert_eq!(called["isError"], false, "the call answered {called}");
    let phases: Vec<Value> = events(&harness.policy_log(), mark, "op")
        .into_iter()
        .map(|op| op["phase"].clone())
        .collect();
    assert_eq!(phases, ["after"]);
    harness.teardown();
}

#[test]
fn a_proxied_failure_then_success_opens_one_tool_error_and_resolves_it() {
    let harness = native_harness();
    let mcp = harness.mcp_session();
    let call = |fail: bool| {
        harness.mcp_tool(
            &mcp,
            "call_tool",
            json!({
                "server_name": "fixture-echo",
                "tool_name": "fail_when",
                // The tracker keys a tool error by its path, so both calls name one target.
                "arguments": {"path": "fixture/target.txt", "fail": fail},
                "session_id": OWN_SESSION,
            }),
        )
    };
    let open_errors = || {
        let rows = harness.query(
            "SELECT COALESCE(variables->'open_tool_errors', 'null'::jsonb)::text
             FROM session_variables WHERE session_id = $1::text::uuid",
            &[&OWN_SESSION],
        );
        let records = rows.first().map_or(Value::Null, |row| {
            serde_json::from_str(&row.get::<_, String>(0)).unwrap_or(Value::Null)
        });
        match records {
            Value::Array(items) => items.len(),
            Value::Object(items) => items.len(),
            _ => 0,
        }
    };

    let failed = call(true);
    assert_eq!(
        failed["isError"], true,
        "the failing call answered {failed}"
    );
    assert_eq!(open_errors(), 1, "one open tool error after the failure");
    let ops = before_ops(&harness.policy_log(), 0);
    assert!(ops.is_empty(), "the failing call ran no before op: {ops:?}");

    let succeeded = call(false);
    assert_eq!(
        succeeded["isError"], false,
        "the succeeding call answered {succeeded}"
    );
    assert_eq!(open_errors(), 0, "the success resolves the open tool error");
    harness.teardown();
}

// ---------------------------------------------------------------------------------------
// Proxy cases through the real endpoint.

/// The records of kind `event` written since `from`.
fn events(log: &[Value], from: usize, event: &str) -> Vec<Value> {
    log[from..]
        .iter()
        .filter(|record| record["event"] == event)
        .cloned()
        .collect()
}

/// The `/mcp` `call_tool` answer for `arguments`.
fn call_tool(harness: &GatewayHarness, mcp: &str, arguments: Value) -> Value {
    harness.mcp_tool(mcp, "call_tool", arguments)
}

/// Creates the rule `name` from `definition` through the backend's rules routes, tagged
/// with the tag every session's rule selection includes.
pub(crate) fn create_rule(harness: &GatewayHarness, name: &str, definition: Value) {
    let authorization = json!({"Authorization": format!("Bearer {}", harness.operator_key())});
    let (status, body) = harness.request(
        "POST",
        "/api/rules",
        authorization.clone(),
        json!({"name": name, "definition": definition}),
    );
    assert_eq!(status, 201, "creating rule {name} answered {body}");
    let (status, body) = harness.request(
        "PUT",
        &format!("/api/rules/{name}"),
        authorization,
        json!({"tags": ["default"]}),
    );
    assert_eq!(status, 200, "tagging rule {name} answered {body}");
}

/// Seeds a second user and a machine that user owns, after the daemon has started (the
/// daemon admits exactly one installed user at startup).
fn seed_other_user(harness: &GatewayHarness) {
    harness.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1::text::uuid, 'other-user@example.test', 'Other User', 'unused')",
        &[&OTHER_USER],
    );
    harness.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
        &[&OTHER_MACHINE, &OTHER_USER],
    );
}

/// The one before op since `mark`, its reply, and the endpoint's dispatch projects.
fn one_decision(harness: &GatewayHarness, mark: usize) -> (Value, Vec<Value>) {
    let log = harness.policy_log();
    let replies = events(&log, mark, "op_reply")
        .into_iter()
        .filter(|reply| reply["phase"] == "before")
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 1, "one before op: {log:?}");
    assert_eq!(log[mark]["event"], "op", "the op runs first: {log:?}");
    assert_eq!(
        passes_outside_the_op(&log, mark),
        0,
        "the endpoint runs no pass: {log:?}"
    );
    let projects = events(&log, mark, "endpoint_project")
        .into_iter()
        .map(|record| record["project_id"].clone())
        .collect();
    (replies[0].clone(), projects)
}

#[test]
fn a_gobby_namespace_tool_answers_through_the_endpoint_with_one_op_first() {
    let harness = native_harness();
    let mcp = harness.mcp_session();
    let mark = harness.policy_log().len();
    let answered = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": "gobby",
            "tool_name": "daemon_execution_probe",
            "arguments": {},
            "session_id": OWN_SESSION,
        }),
    );
    assert_eq!(
        answered["isError"], false,
        "the namespace call answered {answered}"
    );
    assert!(
        text(&answered).contains("daemon_execution"),
        "the owning server answered {answered}"
    );
    let (reply, projects) = one_decision(&harness, mark);
    assert_eq!(
        (&reply["server_name"], &reply["ticketed"]),
        (&json!(PROBES), &json!(true)),
        "the op decided the owning server with a ticket: {reply}"
    );
    assert_eq!(projects, [reply["dispatch_project_id"].clone()]);
    harness.teardown();
}

#[test]
fn python_results_pages_a_row_the_gateway_wrote() {
    let harness = native_harness();
    let mcp = harness.mcp_session();
    let payload = "gateway-row ".repeat(2_000);
    let answered = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "arguments": {"payload": payload},
            "session_id": OWN_SESSION,
        }),
    );
    let envelope: Value = serde_json::from_str(&text(&answered)).unwrap_or(Value::Null);
    assert_eq!(
        envelope["offloaded"],
        true,
        "the gateway offloaded the result: {}",
        answered.to_string().chars().take(400).collect::<String>()
    );
    let result_id = envelope["result_id"]
        .as_str()
        .expect("the envelope names its stored result")
        .to_owned();
    let rows = harness.query(
        "SELECT server_name, tool_name FROM tool_results ORDER BY created_at",
        &[],
    );
    let stored: Vec<(String, String)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    assert_eq!(
        stored,
        [("fixture-echo".to_owned(), "echo_payload".to_owned())],
        "the gateway wrote one row"
    );

    let page = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": "gobby-results",
            "tool_name": "get_tool_result",
            "arguments": {"result_id": result_id, "offset": 0, "limit": 2_000},
            "session_id": OWN_SESSION,
        }),
    );
    assert_eq!(page["isError"], false, "get_tool_result answered {page}");
    assert!(
        text(&page).contains("gateway-row"),
        "Python pages the gateway's row: {page}"
    );
    let found = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": "gobby-results",
            "tool_name": "search_tool_result",
            "arguments": {"result_id": result_id, "query": "gateway-row"},
            "session_id": OWN_SESSION,
        }),
    );
    assert_eq!(
        found["isError"], false,
        "search_tool_result answered {found}"
    );
    assert!(
        text(&found).contains("gateway-row"),
        "Python searches the gateway's row: {found}"
    );
    harness.teardown();
}

/// Each call's result is large, so its stored row names the project and the session it ran in.
#[test]
fn an_external_call_runs_in_the_decided_project_on_every_case() {
    let harness = GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            seed_session(context, OWN_SESSION, SEED_MACHINE_ID, SEED_PROJECT_ID)?;
            crate::common::gw2_harness::seed_project(context, OTHER_PROJECT, "fixture-other")
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        connect_fixture: false,
    });
    let mcp = harness.mcp_session();
    let rewritten = format!("rewritten at length {}", large_payload());
    for (rule, asked, sent) in [
        (
            "fixture-rewrite-echo",
            "rewrite me",
            "rewritten by the rule",
        ),
        (
            "fixture-rewrite-echo-large",
            "rewrite me at length",
            rewritten.as_str(),
        ),
    ] {
        create_rule(
            &harness,
            rule,
            json!({
                "event": "before_tool",
                "when": format!(
                    "(event.data.get('tool_input') or {{}}).get('tool_name') == 'echo_payload' \
                     and ((event.data.get('tool_input') or {{}}).get('arguments') or {{}})\
                     .get('payload') == '{asked}'"
                ),
                "effects": [{
                    "type": "rewrite_input",
                    // A proxied call's updates apply to its arguments.
                    "input_updates": {"payload": sent},
                }],
            }),
        );
    }
    // Each case with the project its result is stored in, or none for a small result, and the
    // text its answer or its stored row holds.
    let cases = [
        (
            "the session's project",
            json!({"arguments": {"payload": format!("plain {}", large_payload())}}),
            Some(SEED_PROJECT_ID),
            "plain stored-row",
        ),
        (
            "an explicit other project",
            json!({
                "arguments": {"payload": format!("explicit {}", large_payload())},
                "project_id": OTHER_PROJECT,
            }),
            Some(OTHER_PROJECT),
            "explicit stored-row",
        ),
        (
            "a rule-rewritten call",
            json!({"arguments": {"payload": "rewrite me"}}),
            None,
            "rewritten by the rule",
        ),
        (
            "a call rewritten to a large one",
            json!({"arguments": {"payload": "rewrite me at length"}}),
            Some(SEED_PROJECT_ID),
            "rewritten at length stored-row",
        ),
    ];
    for (case, extra, project, expected) in cases {
        let mut arguments = json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "session_id": OWN_SESSION,
        });
        for (key, value) in extra.as_object().expect("case fields") {
            arguments[key] = value.clone();
        }
        let mark = harness.policy_log().len();
        let stored = stored_results(&harness).len();
        let answered = call_tool(&harness, &mcp, arguments);
        let shown: String = answered.to_string().chars().take(400).collect();
        assert_eq!(answered["isError"], false, "{case} answered {shown}");
        assert!(
            !answered.to_string().contains("DISPATCH_SCOPE_MISMATCH"),
            "{case} answered {shown}"
        );
        let log = harness.policy_log();
        assert!(
            before_ops(&log, mark).is_empty(),
            "{case}: the worker decided nothing: {log:?}"
        );
        let Some(project) = project else {
            assert_eq!(text(&answered), expected, "{case}: {shown}");
            assert_eq!(stored_results(&harness).len(), stored, "{case}");
            continue;
        };
        assert_eq!(
            stored_results(&harness)[stored..],
            [(project.to_owned(), Some(OWN_SESSION.to_owned()))],
            "{case}: the project and session of the one stored result"
        );
        let held: bool = harness.query(
            "SELECT strpos(content::text, $1) > 0 FROM tool_results
             ORDER BY created_at DESC LIMIT 1",
            &[&expected],
        )[0]
        .get(0);
        assert!(held, "{case}: the stored result holds {expected:?}");
    }
    harness.teardown();
}

/// A `call_tool` whose caller `session_id` resolves to no session answers Python's caller
/// refusal text, with no op frame, no endpoint send and no handler call.
#[test]
fn a_caller_session_that_resolves_to_nothing_is_refused_with_pythons_text() {
    let harness = native_harness();
    let mcp = harness.mcp_session();
    let mark = harness.policy_log().len();
    let answered = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "arguments": {"payload": "nobody"},
            "session_id": UNKNOWN_SESSION,
        }),
    );
    assert_eq!(
        answered,
        json!({
            "content": [{
                "type": "text",
                "text": format!(
                    "Error: session_id '{UNKNOWN_SESSION}' not found. Use a session UUID, \
                     <project>#N, or local #N reference."
                ),
            }],
            "isError": true,
        })
    );
    let log = harness.policy_log();
    assert!(
        log[mark..].is_empty(),
        "no op, endpoint send or handler call: {log:?}"
    );
    harness.teardown();
}

/// A real worker replacement after the op decided an allow and before the gateway acted on
/// it: the worker holding the decided allow is killed and gdaemon launches the next
/// generation. The caller gets no effect, and nothing reaches the endpoint or a handler. A
/// worker decides an external call only while the hooks route is on Proxy.
#[test]
fn a_worker_replaced_while_it_holds_a_decided_allow_sends_nothing() {
    let harness = GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            crate::mcp_gw2_stdio::configure_proxy_hooks(context.home)?;
            seed_session(context, OWN_SESSION, SEED_MACHINE_ID, SEED_PROJECT_ID)
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        connect_fixture: false,
    });
    let mcp = harness.mcp_session();
    let mark = harness.policy_log().len();
    let ((status, body), (old, new)) = std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            harness.mcp_tool_answer(
                &mcp,
                "call_tool",
                json!({
                    "server_name": "fixture-echo",
                    "tool_name": "echo_payload",
                    "arguments": {"payload": HOLD_PAYLOAD},
                    "session_id": OWN_SESSION,
                }),
            )
        });
        let replaced = harness.replace_held_worker();
        (call.join().expect("the held call answers"), replaced)
    });
    assert_ne!(old, new);
    let answered: Value = body
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .and_then(|data| serde_json::from_str(data.trim()).ok())
        .unwrap_or(Value::Null);
    assert_eq!(
        (status, answered["result"].clone()),
        (
            200,
            json!({
                "content": [{"type": "text", "text": "Error: policy evaluation unavailable"}],
                "isError": true,
            })
        ),
        "the caller got the gateway's fail-closed answer: {body}"
    );
    let log = harness.policy_log();
    assert_eq!(
        before_ops(&log, mark).len(),
        1,
        "one op decided the call: {log:?}"
    );
    assert!(
        events(&log, mark, "op_reply").is_empty(),
        "the held worker never answered: {log:?}"
    );
    assert!(
        events(&log, mark, "endpoint_project").is_empty()
            && events(&log, mark, "dispatch").is_empty(),
        "nothing reached the endpoint or a handler: {log:?}"
    );
    harness.teardown();
}

#[test]
fn an_openapi_result_is_repaired_before_a_synthetic_after_rule_reads_it() {
    let harness = GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            seed_session_from(
                context,
                PIPELINE_SESSION,
                SEED_MACHINE_ID,
                SEED_PROJECT_ID,
                "pipeline",
            )?;
            seed_echo_server(context, REPAIRED)
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        connect_fixture: false,
    });
    let spec = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/gw2_repair_spec.json")
        .canonicalize()
        .expect("the repair fixture exists");
    let values = json!({
        "output_validation": "repair",
        "repair_null_policy": "drop",
        "spec_path": spec,
    });
    harness.execute(
        "INSERT INTO mcp_server_templates (id, name, project_id, definition, definition_hash)
         SELECT $1::text::uuid, 'fixture-repair', project_id, '{\"output_repair\": true}'::jsonb,
                'fixture-repair'
         FROM mcp_servers WHERE name = $2",
        &[&REPAIR_TEMPLATE, &REPAIRED],
    );
    let linked = harness.execute(
        "UPDATE mcp_servers SET template_id = $1::text::uuid, template_values = $2::text::jsonb
         WHERE name = $3",
        &[&REPAIR_TEMPLATE, &values.to_string(), &REPAIRED],
    );
    assert_eq!(linked, 1, "the repaired server names its template");
    let mcp = harness.mcp_session();
    create_rule(
        &harness,
        "fixture-read-repaired-output",
        json!({
            "event": "after_tool",
            "when": format!("event.data.get('mcp_server') == '{REPAIRED}'"),
            "effects": [{
                "type": "set_variable",
                "variable": "fixture_repaired_output",
                "value": "str(event.data.get('tool_output'))",
            }],
        }),
    );
    let answered = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": REPAIRED,
            "tool_name": "echo_payload",
            "arguments": {"payload": "{\"id\": 7}"},
            "session_id": PIPELINE_SESSION,
        }),
    );
    assert!(
        text(&answered).contains("{\"id\": \"7\"}"),
        "the endpoint answered the repaired output: {answered}"
    );
    let rows = harness.query(
        "SELECT COALESCE(variables->>'fixture_repaired_output', '') FROM session_variables
         WHERE session_id = $1::text::uuid",
        &[&PIPELINE_SESSION],
    );
    let read = rows
        .first()
        .map(|row| row.get::<_, String>(0))
        .unwrap_or_default();
    assert!(
        read.contains("'id': '7'")
            && read.contains("schema_deviations")
            && read.contains("coerced"),
        "the after rule read the repaired output: {read:?}"
    );
    harness.teardown();
}

/// The value the session variable `name` holds for `session`, or empty.
fn session_variable(harness: &GatewayHarness, session: &str, name: &str) -> String {
    let rows = harness.query(
        "SELECT COALESCE(variables->>$2, '') FROM session_variables
         WHERE session_id = $1::text::uuid",
        &[&session, &name],
    );
    rows.first()
        .map(|row| row.get::<_, String>(0))
        .unwrap_or_default()
}

/// A Proxy result that is an MCP tool result reaches a synthetic after rule as the model, so
/// the rule reads its `content` blocks.
#[test]
fn an_after_rule_reads_the_content_of_a_proxied_tool_result() {
    let harness = GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            seed_session_from(
                context,
                PIPELINE_SESSION,
                SEED_MACHINE_ID,
                SEED_PROJECT_ID,
                "pipeline",
            )
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        connect_fixture: false,
    });
    let mcp = harness.mcp_session();
    create_rule(
        &harness,
        "fixture-read-output-content",
        json!({
            "event": "after_tool",
            "when": "event.data.get('mcp_server') == 'fixture-echo'",
            "effects": [{
                "type": "set_variable",
                "variable": "fixture_output_text",
                "value": "event.data.get('tool_output').content[0].text",
            }],
        }),
    );
    let answered = call_tool(
        &harness,
        &mcp,
        json!({
            "server_name": "fixture-echo",
            "tool_name": "echo_payload",
            "arguments": {"payload": "read through content"},
            "session_id": PIPELINE_SESSION,
        }),
    );
    assert_eq!(text(&answered), "read through content", "{answered}");
    assert_eq!(
        session_variable(&harness, PIPELINE_SESSION, "fixture_output_text"),
        "read through content"
    );
    harness.teardown();
}

// ---------------------------------------------------------------------------------------
// Daemon-owned calls from an in-process caller.

/// A caller for the harness's Python backend, proving the front door with its secret.
fn backend_caller(harness: &GatewayHarness) -> InternalCaller {
    let auth = AuthState::new(harness.front_door_secret(), None, PathBuf::new())
        .expect("the published secret is a header value");
    InternalCaller::new(FrontDoorState::new(
        harness.backend_address(),
        BackendState::Down,
        Arc::new(auth),
    ))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

async fn read(response: axum::http::Response<Body>) -> (u16, Value) {
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read the endpoint reply")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The daemon-owned call of `tool` on the probe registry with `arguments`, under `authority`.
async fn daemon_owned(
    caller: &InternalCaller,
    authority: &DaemonOwnedAuthority,
    tool: &str,
    arguments: Value,
) -> (u16, Value) {
    let body = json!({
        "surface": "daemon", "server_name": PROBES, "tool_name": tool,
        "arguments": arguments, "cli_internal": false,
    });
    let response = caller
        .forward_daemon_owned(authority, body)
        .await
        .expect("send the daemon-owned call");
    read(response).await
}

/// The same compat call body forwarded for an API key instead.
async fn api_key_call(caller: &InternalCaller, identity: KeyIdentity, body: Value) -> (u16, Value) {
    let (mut parts, ()) = Request::new(()).into_parts();
    parts
        .extensions
        .insert(VerifiedCredential::ApiKey(identity));
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let outbound = OutboundRequest {
        method: Method::POST,
        path: COMPAT_CALL_PATH.to_owned(),
        query: None,
        headers,
        body: Body::from(serde_json::to_vec(&body).expect("a JSON body")),
    };
    let response = caller
        .forward(&parts, outbound)
        .await
        .expect("send the API key call");
    read(response).await
}

/// The probe's own answer inside a compat reply.
fn probed(reply: &Value) -> Value {
    let result = &reply["result"];
    if result.get("daemon_execution").is_some() {
        result.clone()
    } else {
        result["result"].clone()
    }
}

/// The installed user and the operator key's identity.
fn operator_identity(harness: &GatewayHarness) -> KeyIdentity {
    let rows = harness.query(
        "SELECT user_id::text, id::text FROM api_keys ORDER BY created_at LIMIT 1",
        &[],
    );
    let row = rows.first().expect("the seed installed an operator key");
    KeyIdentity {
        user_id: row.get(0),
        machine_id: SEED_MACHINE_ID.to_owned(),
        key_id: row.get(1),
    }
}

#[test]
fn a_daemon_owned_call_reaches_a_daemon_execution_only_tool_and_an_api_key_one_is_refused() {
    let harness = native_harness();
    harness.mcp_session();
    let caller = backend_caller(&harness);
    let identity = operator_identity(&harness);
    let authority = DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(None, None, None))
        .expect("a daemon-owned caller has an authority");
    runtime().block_on(async {
        let (status, reply) =
            daemon_owned(&caller, &authority, "daemon_execution_probe", json!({})).await;
        assert_eq!(status, 200, "the daemon-owned call answered {reply}");
        assert_eq!(
            probed(&reply)["daemon_execution"],
            true,
            "the tool saw daemon execution: {reply}"
        );

        let marked = json!({
            "surface": "daemon", "server_name": PROBES, "tool_name": "daemon_execution_probe",
            "arguments": {}, "cli_internal": false, "authority": authority.to_wire(),
        });
        let (status, reply) = api_key_call(&caller, identity.clone(), marked).await;
        assert_eq!(
            (status, &reply),
            (400, &json!({"error": "daemon_owned_not_allowed"})),
            "an API key call with the daemon-owned body is refused"
        );

        let unmarked = json!({
            "surface": "rest", "server_name": PROBES, "tool_name": "daemon_execution_probe",
            "arguments": {}, "cli_internal": false,
        });
        let (status, reply) = api_key_call(&caller, identity, unmarked).await;
        assert_eq!(status, 200, "the unmarked call answered {reply}");
        assert_eq!(
            probed(&reply)["daemon_execution"],
            false,
            "the unmarked call reaches the tool without daemon execution: {reply}"
        );
    });
    harness.teardown();
}

#[test]
fn daemon_owned_launcher_scopes_check_machine_ownership_as_python_does() {
    let harness = native_harness();
    harness.mcp_session();
    seed_other_user(&harness);
    let caller = backend_caller(&harness);
    let user = operator_identity(&harness).user_id;
    let agent = |machine_id: &str| {
        Caller::Agent(AgentClaims {
            kind: "agent_run".into(),
            session_id: OWN_SESSION.into(),
            project_id: SEED_PROJECT_ID.into(),
            machine_id: machine_id.into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 4_000_000_000,
        })
    };
    let api_key = Caller::ApiKey {
        user_id: user.clone(),
        machine_id: SEED_MACHINE_ID.into(),
        key_id: "fixture-key".into(),
    };
    runtime().block_on(async {
        let pool = Pool::build(
            harness.database_url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-gw2-harness-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let probe = |authority: DaemonOwnedAuthority, machine: &'static str| {
            let caller = &caller;
            async move {
                let (status, reply) = daemon_owned(
                    caller,
                    &authority,
                    "machine_owned_probe",
                    json!({"machine_id": machine}),
                )
                .await;
                assert_eq!(status, 200, "the probe answered {reply}");
                let seen = probed(&reply);
                (
                    seen["caller_bound"].clone(),
                    seen["caller_user"].clone(),
                    seen["allowed"].clone(),
                    seen["code"].clone(),
                )
            }
        };
        let authority = |launcher: Option<&Caller>, owner: Option<String>| {
            DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(launcher, owner, None))
                .expect("a daemon-owned authority")
        };
        let not_owned = json!("machine_not_owned");

        // (i) No launcher: unbound, so another user's machine is allowed.
        assert_eq!(
            probe(authority(None, None), OTHER_MACHINE).await,
            (json!(false), Value::Null, json!(true), Value::Null),
            "no launcher"
        );

        // (ii) An agent launcher on a machine the installed user owns binds that owner.
        let launcher = agent(SEED_MACHINE_ID);
        let owner = machine_owner(&pool, SEED_MACHINE_ID).await;
        assert_eq!(owner.as_deref(), Some(user.as_str()));
        assert_eq!(
            probe(authority(Some(&launcher), owner.clone()), SEED_MACHINE_ID).await,
            (json!(true), json!(user), json!(true), Value::Null),
            "an agent launcher on its owner's machine"
        );
        assert_eq!(
            probe(authority(Some(&launcher), owner), OTHER_MACHINE).await,
            (json!(true), json!(user), json!(false), not_owned.clone()),
            "an agent launcher on another user's machine"
        );

        // (iii) An agent launcher whose machine has no row binds no user.
        let launcher = agent(UNKNOWN_MACHINE);
        let owner = machine_owner(&pool, UNKNOWN_MACHINE).await;
        assert_eq!(owner, None);
        assert_eq!(
            probe(authority(Some(&launcher), owner), OTHER_MACHINE).await,
            (json!(true), Value::Null, json!(false), not_owned.clone()),
            "an agent launcher with no machine row"
        );

        // (iv) An API key launcher binds its user, as (ii) does.
        assert_eq!(
            probe(authority(Some(&api_key), None), SEED_MACHINE_ID).await,
            (json!(true), json!(user), json!(true), Value::Null),
            "an API key launcher on its user's machine"
        );
        assert_eq!(
            probe(authority(Some(&api_key), None), OTHER_MACHINE).await,
            (json!(true), json!(user), json!(false), not_owned),
            "an API key launcher on another user's machine"
        );
    });
    harness.teardown();
}
