#![cfg(unix)]

//! gmcp, the stdio MCP server, against the full-daemon harness on the all-Proxy mount.
//!
//! gmcp reaches the daemon only through the REST routes, so a stdio call exercises them
//! end to end. Its three meta-tools are checked against Python's stdio server, the server it
//! replaces, on the same daemon and session. The corpus's stdio MCP cases replay through the
//! same workspace-built gmcp driver over the stdio transport. No stdio case replays equal yet:
//! each difference from the Python recording is a tracked divergence below, and its test
//! asserts the difference exactly, so the test fails once gmcp's answer changes.

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::gw2_harness::{
    FIXTURE_NAME, GatewayHarness, GmcpStdio, HarnessOptions, ReplayClaims, STDIO_REPLAYS,
    seed_recorded_fixtures, stdio_exchange, unseed_echo_server,
};
use crate::http_replay::corpus::{self, Case, Kind};
use crate::http_replay::{Transports, mcp_session, observe, open_window, v3_manifest};

/// A difference between gmcp's stdio answer and Python's recorded one, tracked until gmcp's
/// answer changes.
struct Divergence {
    /// The stdio corpus cases whose replay shows the difference.
    cases: &'static [&'static str],
    /// What differs.
    difference: &'static str,
    /// Who changes gmcp's answer.
    owner: &'static str,
    /// The checkpoint the difference blocks.
    blocks: &'static str,
    /// The gmcp source of the answer.
    source: &'static str,
}

/// The stdio cases whose only difference is gmcp's `resultType` key.
const RESULT_TYPE_ONLY: [&str; 5] = [
    "projects_stdio_init_project_named",
    "mux_stdio_list_mcp_servers",
    "mux_stdio_add_mcp_server",
    "mux_stdio_remove_mcp_server",
    "mux_stdio_import_mcp_server",
];

/// The stdio cases a client with no session-bound credential sends, answered locally.
const UNBOUND: [&str; 4] = [
    "mcp_stdio_gobby_list_tools",
    "mux_stdio_add_mcp_server_unbound",
    "mux_stdio_remove_mcp_server_unbound",
    "mux_stdio_import_mcp_server_unbound",
];

/// The stdio case that calls `init_project` with no arguments.
const INIT_PROJECT_NO_ARGUMENTS: [&str; 1] = ["projects_stdio_init_project"];

/// Every stdio corpus case, by the divergences its replay shows.
const DIVERGENCES: [Divergence; 3] = [
    Divergence {
        cases: &[
            "mcp_stdio_gobby_list_tools",
            "projects_stdio_init_project",
            "projects_stdio_init_project_named",
            "mux_stdio_list_mcp_servers",
            "mux_stdio_add_mcp_server",
            "mux_stdio_add_mcp_server_unbound",
            "mux_stdio_remove_mcp_server",
            "mux_stdio_remove_mcp_server_unbound",
            "mux_stdio_import_mcp_server",
            "mux_stdio_import_mcp_server_unbound",
        ],
        difference: "gmcp's JSON-RPC result carries resultType \"complete\"; Python's carries none",
        owner: "MCP-CRATE",
        blocks: "CP-WAVE5-CUT",
        source: "crates/gmcp (the rmcp CallToolResult it serializes)",
    },
    Divergence {
        cases: &UNBOUND,
        difference: "the session_credential_unbound refusal's error text is gmcp's, not Python's",
        owner: "MCP-CRATE",
        blocks: "CP-WAVE5-CUT",
        source: "crates/gmcp/src/daemon.rs unbound_refusal",
    },
    Divergence {
        cases: &INIT_PROJECT_NO_ARGUMENTS,
        difference: "init_project with no arguments answers gmcp's CLI-access refusal, where Python \
                     answers its argument validation error with isError true",
        owner: "MCP-CRATE",
        blocks: "CP-WAVE5-CUT",
        source: "crates/gmcp/src/tools.rs init_project",
    },
];

/// Python's recorded refusal text for a client with no session-bound credential.
const PYTHON_UNBOUND: &str = "no session credential is bound to this CLI process; the \
    session's SessionStart hook must run from this CLI before its MCP tools can act. A Codex TUI \
    attached to Codex's shared app-server daemon cannot be bound to one session: relaunch it \
    with `codex resume --no-daemon <session id>` (or `codex --no-daemon`)";

/// gmcp's refusal text for a client with no session-bound credential.
const GMCP_UNBOUND: &str = "this session has no session-bound credential, so the request was \
    not sent; start the session from its CLI so its SessionStart hook stores one. A Codex \
    thread on Codex's shared app-server binds once its start has registered it to that worker \
    and its session exists; if it still cannot, relaunch it with `codex resume --no-daemon \
    <session id>` (or `codex --no-daemon`)";

/// gmcp's `init_project` answer, whatever its arguments.
const GMCP_INIT_PROJECT: &str = "Project initialization requires CLI access. Use 'gobby init' \
    command instead.";

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a test runtime")
}

/// The v3 corpus's stdio MCP cases.
fn stdio_cases() -> Vec<Case> {
    corpus::load_manifest(&v3_manifest())
        .expect("v3 manifest")
        .into_iter()
        .filter(|case| case.kind == Kind::Mcp && mcp_session::transport(case) == Some("stdio"))
        .collect()
}

/// Each case named in `names` observed through the replay driver with `gmcp`, with its
/// recording.
fn replayed(gmcp: &GmcpStdio, names: &[&str]) -> Vec<(String, Value, Value)> {
    let cases: Vec<Case> = stdio_cases()
        .into_iter()
        .filter(|case| names.contains(&case.name.as_str()))
        .collect();
    assert_eq!(
        cases.len(),
        names.len(),
        "every named case is a stdio corpus case"
    );
    let mut transports = Transports::recorded();
    transports.gmcp = Some(gmcp.clone());
    let home = tempfile::tempdir().expect("home");
    runtime().block_on(async {
        let mut replayed = Vec::new();
        for case in &cases {
            let observed = observe(case, home.path(), &open_window(), &transports)
                .await
                .unwrap_or_else(|error| {
                    panic!("{} is observed through gmcp: {error:?}", case.name)
                });
            let recorded = case.response.clone().expect("a stdio case has a recording");
            replayed.push((case.name.clone(), observed.response, recorded));
        }
        replayed
    })
}

/// `answer` with gmcp's `resultType` key added to its result.
fn with_result_type(answer: &Value) -> Value {
    let mut answer = answer.clone();
    answer["result"]["resultType"] = json!("complete");
    answer
}

/// gmcp's whole answer to the unbound case `name`, whose Python answer is `recorded`: the
/// recording with gmcp's refusal text in place of Python's, and `resultType` added.
pub(crate) fn unbound_answer(name: &str, recorded: &Value) -> Value {
    assert_eq!(
        recorded["result"]["structuredContent"]["error"], PYTHON_UNBOUND,
        "{name}: Python's refusal text"
    );
    let mut expected = with_result_type(recorded);
    expected["result"]["structuredContent"]["error"] = json!(GMCP_UNBOUND);
    let text = recorded["result"]["content"][0]["text"]
        .as_str()
        .expect("a text block")
        .replace(PYTHON_UNBOUND, GMCP_UNBOUND);
    expected["result"]["content"][0]["text"] = json!(text);
    expected
}

fn teardown(harness: Arc<GatewayHarness>) {
    Arc::try_unwrap(harness)
        .ok()
        .expect("one harness owner")
        .teardown();
}

#[test]
fn every_stdio_case_is_tracked_with_its_owner_and_checkpoint() {
    let all: BTreeSet<&str> = DIVERGENCES[0].cases.iter().copied().collect();
    let cases: Vec<String> = stdio_cases().into_iter().map(|case| case.name).collect();
    assert_eq!(cases.len(), 10, "ten stdio corpus cases");
    assert_eq!(
        cases.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        all,
        "every stdio case shows the result-type divergence"
    );
    // Lists, not sets, so a case named twice differs. The driver refuses a replay this table
    // does not name, so the table is every replay there is.
    let mut owned: Vec<&str> = STDIO_REPLAYS.iter().map(|(case, _)| *case).collect();
    owned.sort_unstable();
    let mut recorded: Vec<&str> = cases.iter().map(String::as_str).collect();
    recorded.sort_unstable();
    assert_eq!(owned, recorded, "every stdio case has one replay test");
    for divergence in &DIVERGENCES {
        assert!(
            !divergence.difference.is_empty()
                && divergence.owner == "MCP-CRATE"
                && divergence.blocks == "CP-WAVE5-CUT"
                && !divergence.source.is_empty(),
            "{} names its owner and checkpoint",
            divergence.difference
        );
    }
}

#[test]
fn a_second_replay_of_a_stdio_case_is_refused() {
    let claims = ReplayClaims::new();
    let (case, owner) = STDIO_REPLAYS[0];
    let (_, other) = STDIO_REPLAYS[1];
    assert!(
        claims.claim(other, case).is_err(),
        "a test that does not own the case cannot replay it"
    );
    assert_eq!(claims.claim(owner, case), Ok(()));
    assert!(
        claims.claim(owner, case).is_err(),
        "its own test replays it once"
    );
}

#[test]
fn a_stdio_server_that_closes_its_stdin_is_killed_and_reaped() {
    let home = tempfile::tempdir().expect("home");
    let pid_file = home.path().join("pid");
    let ended_file = home.path().join("ended");
    let mut server = Command::new("/bin/sh");
    // It ends by itself after about 30 s, so this test ends even if nothing kills it.
    server
        .args([
            "-c",
            "echo $$ > \"$0\"; exec 0<&-; i=0; while [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); \
             done; echo ended > \"$1\"",
        ])
        .args([&pid_file, &ended_file]);
    // Larger than a pipe holds, so the write is still running when the server closes its stdin.
    let arguments = json!({"payload": "x".repeat(1 << 20)});
    let error = stdio_exchange(server, "echo_payload", &arguments, Duration::from_secs(120))
        .expect_err("a server with no stdin cannot reply");
    assert!(
        error.contains("write to the stdio server's stdin"),
        "{error}"
    );
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("the server's pid")
        .trim()
        .parse()
        .expect("a pid");
    // SAFETY: signal 0 only checks that the process exists; an unreaped one still does.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "the server is gone");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert!(
        !ended_file.exists(),
        "the server was killed, not waited out"
    );
}

#[test]
fn lines_that_are_not_the_reply_do_not_extend_the_deadline() {
    let home = tempfile::tempdir().expect("home");
    let ended_file = home.path().join("ended");
    let mut server = Command::new("/bin/sh");
    // It writes for at least 10 s and then ends, so this test ends, and fails, even if each
    // line restarts the wait.
    server
        .args([
            "-c",
            "i=0; while [ $i -lt 200 ]; do \
             echo '{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}'; \
             sleep 0.05; i=$((i+1)); done; echo ended > \"$0\"",
        ])
        .arg(&ended_file);
    // The server never replies, so this limit always runs out.
    let error = stdio_exchange(server, "echo_payload", &json!({}), Duration::from_secs(1))
        .expect_err("the server never replies");
    assert!(error.contains("before the deadline"), "{error}");
    assert!(
        !ended_file.exists(),
        "the deadline ended the exchange, not the server's last line"
    );
}

#[test]
fn stdio_cases_differ_from_python_only_by_gmcps_result_type() {
    // The listing case was recorded on a daemon carrying its family's startup fixtures.
    let family = stdio_cases()
        .into_iter()
        .find(|case| case.name == RESULT_TYPE_ONLY[1])
        .expect("the listing case")
        .family;
    let harness = Arc::new(GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(move |context| {
            unseed_echo_server(context)?;
            seed_recorded_fixtures(context, &family)
        })),
        ..HarnessOptions::default()
    }));
    let replayed = replayed(&harness.gmcp_stdio(), &RESULT_TYPE_ONLY);
    teardown(harness);
    for (name, observed, recorded) in replayed {
        assert!(
            recorded["result"].get("resultType").is_none(),
            "{name}: Python's answer has no resultType"
        );
        assert_eq!(
            observed,
            with_result_type(&recorded),
            "{name}: gmcp answers the recording with resultType added"
        );
    }
}

#[test]
fn unbound_stdio_cases_answer_gmcps_refusal_text() {
    let harness = Arc::new(GatewayHarness::start(HarnessOptions::default()));
    // The first unbound case replays in the HTTP replay driver's stdio transport test.
    let replayed = replayed(&harness.gmcp_stdio(), &UNBOUND[1..]);
    teardown(harness);
    for (name, observed, recorded) in replayed {
        assert_eq!(
            observed,
            unbound_answer(&name, &recorded),
            "{name}: gmcp's refusal text"
        );
    }
}

#[test]
fn init_project_without_arguments_answers_gmcps_refusal() {
    let harness = Arc::new(GatewayHarness::start(HarnessOptions::default()));
    let replayed = replayed(&harness.gmcp_stdio(), &INIT_PROJECT_NO_ARGUMENTS);
    teardown(harness);
    let [(name, observed, recorded)] = &replayed[..] else {
        panic!("one init_project case");
    };
    assert_eq!(
        recorded,
        &json!({"jsonrpc": "2.0", "id": 2, "result": {
            "content": [{
                "text": "Error executing tool init_project: 1 validation error for \
                         init_projectArguments\nname\n  Field required [type=missing, \
                         input_value={}, input_type=dict]\n    For further information visit \
                         https://errors.pydantic.dev/2.12/v/missing",
                "type": "text",
            }],
            "isError": true,
        }}),
        "{name}: Python's validation error"
    );
    let refusal = json!({"success": false, "error": GMCP_INIT_PROJECT});
    assert_eq!(
        observed,
        &json!({"jsonrpc": "2.0", "id": 2, "result": {
            "resultType": "complete",
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&refusal).expect("a JSON refusal"),
            }],
            "structuredContent": refusal,
            "isError": false,
        }}),
        "{name}: gmcp's CLI-access refusal"
    );
}

#[test]
fn meta_tools_answer_as_pythons_stdio_server_through_the_rest_routes() {
    let harness = Arc::new(GatewayHarness::start(HarnessOptions {
        connect_fixture: true,
        ..HarnessOptions::default()
    }));
    let gmcp = harness.gmcp_stdio();
    let session = gmcp.bound_session_in("gmcp-stdio-meta-tools");
    let wait_tool =
        serde_json::from_str::<Value>(include_str!("../../gmcp/contracts/mcp_wrapper.v1.json"))
            .expect("the wrapper contract")["wait_tool_names"][0]
            .as_str()
            .expect("a wait tool")
            .to_owned();
    let calls = [
        ("list_tools", json!({"server_name": FIXTURE_NAME})),
        (
            "get_tool_schema",
            json!({"server_name": FIXTURE_NAME, "tool_name": "echo_payload"}),
        ),
        (
            "call_tool",
            json!({"server_name": FIXTURE_NAME, "tool_name": "echo_payload",
                   "arguments": {"payload": "gmcp-stdio"}}),
        ),
        (
            "call_tool",
            json!({"server_name": FIXTURE_NAME, "tool_name": wait_tool, "arguments": {}}),
        ),
    ];
    let answers: Vec<(Value, Value)> = calls
        .iter()
        .map(|(name, arguments)| {
            (
                gmcp.call(name, arguments, Some(&session)),
                gmcp.python_call(name, arguments, Some(&session)),
            )
        })
        .collect();
    drop(gmcp);
    teardown(harness);

    for ((name, arguments), (gmcp_answer, python_answer)) in calls.iter().zip(&answers) {
        assert!(
            python_answer["result"].get("resultType").is_none(),
            "{name} {arguments}: Python's stdio server answers without resultType: {python_answer}"
        );
        assert_eq!(
            *gmcp_answer,
            with_result_type(python_answer),
            "{name} {arguments}: gmcp answers as Python's stdio server plus its resultType"
        );
        assert_eq!(gmcp_answer["id"], json!(2), "{name}: the call's own id");
        assert_eq!(
            gmcp_answer["result"]["isError"],
            json!(false),
            "{name}: {gmcp_answer}"
        );
    }

    let structured = |index: usize| answers[index].0["result"]["structuredContent"].clone();
    let listed = structured(0);
    assert_eq!(listed["success"], json!(true), "{listed}");
    assert_eq!(
        listed["tools"]
            .as_array()
            .expect("the listed tools")
            .iter()
            .map(|tool| tool["name"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("echo_payload"),
            json!("repeat_payload"),
            json!("fail_when")
        ],
        "{listed}"
    );
    assert_eq!(listed["tool_count"], json!(3), "{listed}");

    assert_eq!(
        structured(1),
        json!({"success": true, "tool": {
            "name": "echo_payload",
            "description": "Return the supplied payload.",
            "inputSchema": {
                "type": "object",
                "properties": {"payload": {"title": "Payload", "type": "string"}},
                "required": ["payload"],
                "title": "echo_payloadArguments",
            },
        }})
    );

    let server_info = json!({"io.modelcontextprotocol/serverInfo": {
        "name": FIXTURE_NAME, "version": "",
    }});
    assert_eq!(
        structured(2),
        json!({"success": true, "result": {
            "_meta": server_info,
            "content": [{"type": "text", "text": "gmcp-stdio", "annotations": null, "_meta": null}],
            "structuredContent": {"result": "gmcp-stdio"},
            "isError": false,
            "resultType": "complete",
        }})
    );

    let unknown = format!("Unknown tool: {wait_tool}");
    assert_eq!(
        structured(3),
        json!({"success": false, "error": unknown, "result": {
            "_meta": server_info,
            "content": [{"type": "text", "text": unknown, "annotations": null, "_meta": null}],
            "structuredContent": null,
            "isError": true,
            "resultType": "complete",
        }}),
        "a wait tool's call reaches the connected server, which answers it"
    );
}
