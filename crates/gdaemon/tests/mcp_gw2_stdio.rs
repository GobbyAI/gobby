#![cfg(unix)]

//! gmcp, the stdio MCP server, against the full-daemon harness and the REST routes' fixture.
//!
//! gmcp reaches the daemon only through the REST routes, so a stdio call exercises them
//! end to end. Its three meta-tools are checked against Python's stdio server, the server it
//! replaces, on the same all-Proxy daemon and session, and answer the same for the same Proxy
//! server on the native mount. Production compiles no Native tool, so the harness compiles one
//! Native by name and checks it against the same tool on the all-Proxy daemon. The REST routes'
//! fixture door, whose Python is a stand-in, covers the routes gmcp calls for a Native tool.
//!
//! The corpus's stdio MCP cases replay through the same workspace-built gmcp driver over the
//! stdio transport. The tests compare the whole recorded Python reply, accounting only for
//! the approved omission in the unbound-credential text tracked below.

use std::convert::Infallible;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use gobby_core::family::Extensions;
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::session_credential::{self, SessionCredential, cli_pid_key};
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::routing::{Backend, ToolKey};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::serve::backend_table;
use gobby_test_support::listeners::{bind_loopback, local_addr};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::common::gw2_harness::{
    FIXTURE_NAME, GatewayHarness, GmcpStdio, HarnessOptions, POLICY_PROBE_BOOTSTRAP, ReplayClaims,
    STDIO_REPLAYS, STDIO_REPLY, gmcp_binary, seed_recorded_fixtures, stdio_exchange, stdio_server,
    unseed_echo_server,
};
use crate::common::rest_fixture::{
    AGENT_SESSION, Ctx, DISPATCH_PROJECT, Ep, Fixture, Handed, Hub, NATIVE, NATIVE_BRIEF, REMOTE,
    SIGNING_KEY, TICKET, agent_bearer, allow, seed_agent_sessions,
};
use crate::http_replay::corpus::{self, Case, Kind};
use crate::http_replay::{Transports, mcp_session, observe, open_window, v3_manifest};
use crate::mcp_intercept::CALLER_PROJECT;

/// An approved difference between gmcp's stdio answer and Python's recording.
struct Divergence {
    /// The stdio corpus cases whose replay shows the difference.
    cases: &'static [&'static str],
    /// What differs.
    difference: &'static str,
    /// Who owns gmcp's answer.
    owner: &'static str,
    /// The checkpoint that tracks the approved difference.
    checkpoint: &'static str,
    /// The gmcp source of the answer.
    source: &'static str,
}

/// The stdio case that successfully initializes a named project.
const SUCCESSFUL_CASES: [&str; 1] = ["projects_stdio_init_project_named"];

/// The stdio cases a client with no session-bound credential sends, answered locally.
const UNBOUND: [&str; 4] = [
    "mcp_stdio_gobby_list_tools",
    "mux_stdio_add_mcp_server_unbound",
    "mux_stdio_remove_mcp_server_unbound",
    "mux_stdio_import_mcp_server_unbound",
];

/// The stdio case that calls `init_project` with no arguments.
const INIT_PROJECT_NO_ARGUMENTS: [&str; 1] = ["projects_stdio_init_project"];

const DIVERGENCES: [Divergence; 1] = [Divergence {
    cases: &UNBOUND,
    difference: "session_credential_unbound omits Python's sentence about shared app-server binding",
    owner: "MCP-CRATE",
    checkpoint: "CP-WAVE5-CUT",
    source: "crates/gmcp/src/daemon.rs unbound_refusal",
}];

/// Python's recorded refusal text for a client with no session-bound credential.
const PYTHON_UNBOUND: &str = "no session credential is bound to this CLI process; the \
    session's SessionStart hook must run from this CLI before its MCP tools can act. A Codex TUI \
    attached to Codex's shared app-server daemon cannot be bound to one session: relaunch it \
    with `codex resume --no-daemon <session id>` (or `codex --no-daemon`)";

/// gmcp's refusal text for a client with no session-bound credential.
const GMCP_UNBOUND: &str = "no session credential is bound to this CLI process; the \
    session's SessionStart hook must run from this CLI before its MCP tools can act.";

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
            let response = observe(case, home.path(), &open_window(), &transports)
                .await
                .unwrap_or_else(|error| panic!("{} is observed through gmcp: {error:?}", case.name))
                .response;
            let recorded = case.response.clone().expect("a stdio case has a recording");
            replayed.push((case.name.clone(), response, recorded));
        }
        replayed
    })
}

pub(crate) fn replay_bound_mutation(gmcp: &GmcpStdio, case: &Value) -> Result<Value, String> {
    let mut seed_observed = false;
    let reply = gmcp.replay_with(
        case,
        |harness, seed| {
            let mut database = registry_database(harness);
            let rows_before = registry_rows(&mut database);
            let reply = seed();
            assert!(
                registry_rows(&mut database) != rows_before,
                "{} operator HTTP seed changes stored server rows",
                case["name"],
            );
            seed_observed = true;
            reply
        },
        |harness, call| {
            let mut database = registry_database(harness);
            let rows_before = registry_rows(&mut database);
            let inventory_before = registry_inventory(harness);
            let reply = call();
            assert!(
                registry_rows(&mut database) == rows_before,
                "{} changes no stored server rows",
                case["name"],
            );
            assert!(
                registry_inventory(harness) == inventory_before,
                "{} leaves the registry connection states unchanged",
                case["name"],
            );
            reply
        },
    )?;
    if case["name"] == "mux_stdio_import_mcp_server" {
        assert!(
            seed_observed,
            "the import recording includes its operator seed"
        );
    }
    Ok(reply)
}

fn registry_database(harness: &GatewayHarness) -> postgres::Client {
    postgres::Client::connect(harness.database_url(), postgres::NoTls)
        .expect("isolated registry database")
}

fn registry_rows(database: &mut postgres::Client) -> Vec<Value> {
    database
        .query(
            "SELECT to_jsonb(server) FROM mcp_servers server ORDER BY id",
            &[],
        )
        .expect("read isolated server rows")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

fn registry_inventory(harness: &GatewayHarness) -> Value {
    let (status, response) = harness.request(
        "GET",
        "/api/mcp/servers",
        json!({"Authorization": format!("Bearer {}", harness.operator_key())}),
        Value::Null,
    );
    assert_eq!(status, 200, "operator can observe registry inventory");
    response
}

/// The recorded unbound reply with Python's shared app-server sentence omitted.
pub(crate) fn unbound_answer(name: &str, recorded: &Value) -> Value {
    assert_eq!(
        recorded["result"]["structuredContent"]["error"], PYTHON_UNBOUND,
        "{name}: Python's refusal text"
    );
    let mut expected = recorded.clone();
    expected["result"]["structuredContent"]["error"] = json!(GMCP_UNBOUND);
    let text = recorded["result"]["content"][0]["text"]
        .as_str()
        .expect("a text block")
        .replace(PYTHON_UNBOUND, GMCP_UNBOUND);
    expected["result"]["content"][0]["text"] = json!(text);
    expected
}

pub(crate) fn teardown(harness: Arc<GatewayHarness>) {
    Arc::try_unwrap(harness)
        .ok()
        .expect("one harness owner")
        .teardown();
}

#[test]
fn every_stdio_case_is_tracked_with_its_owner_and_checkpoint() {
    let cases: Vec<String> = stdio_cases().into_iter().map(|case| case.name).collect();
    assert_eq!(cases.len(), 11, "eleven stdio corpus cases");
    // Compare sorted lists so duplicate ownership entries fail just like missing entries.
    let mut owned: Vec<&str> = STDIO_REPLAYS.iter().map(|(case, _)| *case).collect();
    owned.sort_unstable();
    let mut recorded: Vec<&str> = cases.iter().map(String::as_str).collect();
    recorded.sort_unstable();
    assert_eq!(owned, recorded, "every stdio case has one replay test");
    for divergence in &DIVERGENCES {
        assert!(
            !divergence.difference.is_empty()
                && divergence.owner == "MCP-CRATE"
                && divergence.checkpoint == "CP-WAVE5-CUT"
                && divergence.cases.iter().all(|case| recorded.contains(case))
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

pub(crate) fn start_mux_stdio_harness() -> (Arc<GatewayHarness>, Value) {
    // The listing case was recorded on a daemon carrying its family's startup fixtures.
    let family = stdio_cases()
        .into_iter()
        .find(|case| case.name == "mux_stdio_list_mcp_servers")
        .expect("the listing case")
        .family;
    let harness = Arc::new(GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(move |context| {
            unseed_echo_server(context)?;
            seed_recorded_fixtures(context, &family)
        })),
        ..HarnessOptions::default()
    }));
    // Health GET can succeed while public admission still fences the recorded POST.
    let deadline = Instant::now() + STDIO_REPLY;
    let admission_before = loop {
        let (status, body) = harness.request("GET", "/api/health", json!({}), Value::Null);
        let admission = &body["gdaemon"]["admission"];
        let state = admission["state"].as_str();
        if status == 200 && state == Some("open") {
            break admission.clone();
        }
        let waiting = (status == 200 && matches!(state, Some("pending" | "sealed")))
            || (status == 503 && body["backend"]["state"] == "starting");
        assert!(
            waiting && Instant::now() < deadline,
            "fixture admission did not open: HTTP {status}, backend {}, admission {}, generation {}",
            body["backend"]["state"],
            admission["state"],
            admission["generation"]
        );
        std::thread::sleep(Duration::from_millis(500));
    };
    (harness, admission_before)
}

#[test]
fn successful_stdio_cases_match_pythons_recordings() {
    let (harness, admission_before) = start_mux_stdio_harness();
    let replayed = replayed(&harness.gmcp_stdio(), &SUCCESSFUL_CASES);
    let admission_after = if replayed
        .iter()
        .any(|(_, observed, recorded)| observed != recorded)
    {
        let (_, body) = harness.request("GET", "/api/health", json!({}), Value::Null);
        body["gdaemon"]["admission"].clone()
    } else {
        Value::Null
    };
    teardown(harness);
    for (name, observed, recorded) in replayed {
        assert_eq!(
            observed,
            recorded,
            "{name}: Python's recorded answer (admission {} generation {} before replay; {} generation {} after)",
            admission_before["state"],
            admission_before["generation"],
            admission_after["state"],
            admission_after["generation"]
        );
    }
}

#[test]
fn unbound_stdio_cases_omit_only_the_shared_app_server_sentence() {
    let harness = Arc::new(GatewayHarness::start(HarnessOptions::default()));
    // The first unbound case replays in the HTTP replay driver's stdio transport test.
    let replayed = replayed(&harness.gmcp_stdio(), &UNBOUND[1..]);
    teardown(harness);
    for (name, observed, recorded) in replayed {
        assert_eq!(
            observed,
            unbound_answer(&name, &recorded),
            "{name}: Python's recorded refusal with the approved omission"
        );
    }
}

#[test]
fn init_project_without_arguments_matches_pythons_validation_error() {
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
    assert_eq!(
        observed, recorded,
        "{name}: Python's recorded validation error"
    );
}

/// A tool the wrapper contract names as a wait tool.
fn wait_tool() -> String {
    serde_json::from_str::<Value>(include_str!("../../gmcp/contracts/mcp_wrapper.v1.json"))
        .expect("the wrapper contract")["wait_tool_names"][0]
        .as_str()
        .expect("a wait tool")
        .to_owned()
}

/// The three meta-tools' calls on the connected fixture server, the last naming `wait_tool`,
/// which that server does not have.
fn meta_tool_calls(wait_tool: &str) -> [(&'static str, Value); 4] {
    [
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
    ]
}

/// What each of [`meta_tool_calls`] answers on either mount, with its keys in the order gmcp
/// writes them.
fn meta_tool_answers(wait_tool: &str) -> [Value; 4] {
    let server_info = json!({"io.modelcontextprotocol/serverInfo": {
        "name": FIXTURE_NAME, "version": "",
    }});
    let unknown = format!("Unknown tool: {wait_tool}");
    [
        json!({
            "success": true,
            "tools": [
                {
                    "name": "echo_payload",
                    "description": "Return the supplied payload.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"payload": {"title": "Payload", "type": "string"}},
                        "required": ["payload"],
                        "title": "echo_payloadArguments",
                    },
                },
                {
                    "name": "repeat_payload",
                    "description": "Return the supplied payload repeated count times.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "payload": {"title": "Payload", "type": "string"},
                            "count": {"default": 2, "title": "Count", "type": "integer"},
                        },
                        "required": ["payload"],
                        "title": "repeat_payloadArguments",
                    },
                },
                {
                    "name": "fail_when",
                    "description": "Raise for path when fail is true, and answer otherwise.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {"title": "Path", "type": "string"},
                            "fail": {"title": "Fail", "type": "boolean"},
                        },
                        "required": ["path", "fail"],
                        "title": "fail_whenArguments",
                    },
                },
            ],
            "tool_count": 3,
        }),
        json!({"success": true, "tool": {
            "name": "echo_payload",
            "description": "Return the supplied payload.",
            "inputSchema": {
                "type": "object",
                "properties": {"payload": {"title": "Payload", "type": "string"}},
                "required": ["payload"],
                "title": "echo_payloadArguments",
            },
        }}),
        json!({"success": true, "result": {
            "_meta": server_info,
            "content": [{"type": "text", "text": "gmcp-stdio", "annotations": null, "_meta": null}],
            "structuredContent": {"result": "gmcp-stdio"},
            "isError": false,
            "resultType": "complete",
        }}),
        // A wait tool's call reaches the connected server, which answers it.
        json!({"error": unknown, "result": {
            "_meta": server_info,
            "content": [{"type": "text", "text": unknown, "annotations": null, "_meta": null}],
            "structuredContent": null,
            "isError": true,
            "resultType": "complete",
        }, "success": false}),
    ]
}

/// gmcp's whole JSON-RPC reply carrying the tool answer `answer`, as text and as structured
/// content. The text is written from `answer`, so a reply whose text only parses to the same
/// value differs until both went through [`parsed`].
fn gmcp_reply(answer: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 2, "result": {
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(answer).expect("a JSON answer"),
        }],
        "structuredContent": answer,
        "isError": false,
    }})
}

/// The whole of `reply`, with its text block as the JSON it holds. An object's keys may come in
/// any order there, and nothing is left out.
fn parsed(mut reply: Value) -> Value {
    let text = &mut reply["result"]["content"][0]["text"];
    *text = text
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| panic!("a text block that holds JSON: {text}"));
    reply
}

#[test]
fn meta_tools_answer_as_pythons_stdio_server_through_the_rest_routes() {
    let harness = Arc::new(GatewayHarness::start(HarnessOptions {
        native_mount: true,
        connect_fixture: true,
        ..HarnessOptions::default()
    }));
    let gmcp = harness.gmcp_stdio();
    let session = gmcp.bound_session_in("gmcp-stdio-meta-tools");
    let wait_tool = wait_tool();
    let calls = meta_tool_calls(&wait_tool);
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
        assert_eq!(
            gmcp_answer, python_answer,
            "{name} {arguments}: gmcp matches Python's stdio reply"
        );
    }
    let replies: Vec<Value> = answers.into_iter().map(|(gmcp, _)| parsed(gmcp)).collect();
    let expected = meta_tool_answers(&wait_tool);
    assert_eq!(
        replies,
        expected.each_ref().map(|answer| parsed(gmcp_reply(answer)))
    );
}

/// On the full daemon's native mount each meta-tool answers for the external fixture server what
/// the all-Proxy mount answers, and none asks the worker for a decision. The two mounts write an
/// object's keys in their own order, so the text blocks are compared as the JSON they hold.
#[test]
fn meta_tools_answer_on_the_native_mount_as_on_the_proxy_mount() {
    let harness = Arc::new(GatewayHarness::start(HarnessOptions {
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        connect_fixture: true,
        ..HarnessOptions::default()
    }));
    let gmcp = harness.gmcp_stdio();
    let session = gmcp.bound_session_in("gmcp-stdio-native-mount");
    let wait_tool = wait_tool();
    let mut replies = Vec::new();
    let mut decided = Vec::new();
    for (name, arguments) in meta_tool_calls(&wait_tool) {
        let mark = harness.policy_log().len();
        replies.push(gmcp.call(name, &arguments, Some(&session)));
        decided.push(
            harness.policy_log()[mark..]
                .iter()
                .filter(|record| record["event"] == "op" && record["phase"] == "before")
                .map(|op| json!([op["server_name"], op["tool_name"]]))
                .collect::<Vec<_>>(),
        );
    }
    drop(gmcp);
    teardown(harness);

    let expected = meta_tool_answers(&wait_tool);
    let replies: Vec<Value> = replies.into_iter().map(parsed).collect();
    assert_eq!(
        replies,
        expected.each_ref().map(|answer| parsed(gmcp_reply(answer)))
    );
    assert_eq!(
        decided,
        vec![Vec::<Value>::new(); replies.len()],
        "no meta-tool runs a before op in the worker"
    );
}

/// The internal server and the read tool the full-daemon test compiles Native.
const TASKS: &str = "gobby-tasks";
const GET_TASK: &str = "get_task";
/// The task both daemons seed for [`GET_TASK`], under a fixed id because its answer names it.
const TASK: &str = "7e000000-0000-4000-8000-000000000a02";
const TASK_TITLE: &str = "Synthetic task read through gmcp";

/// The production registry over a pool that never connects.
fn unconnected_registry() -> ToolRegistry {
    let settings = PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-gw2-stdio-test".into(),
        acquire_timeout: Duration::from_secs(1),
    };
    let pool = Pool::build("postgresql://test@127.0.0.1:1/test", settings).expect("a lazy pool");
    let mut services = Extensions::new();
    production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::new(pool),
        services: &mut services,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })
    .expect("the production registry")
}

#[test]
fn serve_compiles_every_tool_proxy_when_no_native_tool_is_named() {
    let registry = unconnected_registry();
    let table = backend_table(&registry, &[], None).expect("a table with no Native tool");
    let composed: usize = registry
        .servers()
        .map(|(server, _)| registry.tools(server).count())
        .sum();
    assert!(composed > 0, "the registry composes tools");
    assert_eq!(
        table.entries().count(),
        composed,
        "every composed tool has an entry"
    );
    for (key, backend) in table.entries() {
        assert_eq!(backend, Backend::Proxy, "{key:?}");
    }
}

#[test]
fn serve_refuses_a_native_tool_the_registry_lacks() {
    let unknown = [ToolKey::new(TASKS, "no_such_tool")];
    let error = backend_table(&unconnected_registry(), &unknown, None)
        .err()
        .expect("an unknown tool is refused");
    assert_eq!(
        error.to_string(),
        "gobby-tasks:no_such_tool is not in the gateway registry"
    );
}

/// One meta-tool call for [`GET_TASK`] through gmcp on a full daemon: the reply, and what it made
/// Python do.
struct TaskCall {
    reply: Value,
    /// The [`call_requests`] Python received under `/api/mcp/`.
    requests: Vec<String>,
    /// How often Python's own registry ran [`GET_TASK`].
    python_runs: usize,
    /// The server and tool of each before op the worker decided.
    decided: Vec<Value>,
    /// The before-tool rule hits recorded by the native policy pass for this call.
    native_hits: u64,
}

pub(super) fn configure_proxy_hooks(home: &std::path::Path) -> Result<(), String> {
    let path = home.join("bootstrap.yaml");
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("read fixture bootstrap: {error}"))?;
    let yaml = gobby_runtime::yaml::load(&text)
        .map_err(|_| "parse the seeded fixture bootstrap as YAML".to_string())?;
    let mut bootstrap: Value = serde_json::from_str(&gobby_runtime::json::dumps(&yaml))
        .map_err(|_| "convert the seeded fixture bootstrap to JSON".to_string())?;
    bootstrap["front_door"]["routes"]["hooks"] = json!("proxy");
    bootstrap["front_door"]["routes"]["memory"] = json!("proxy");
    std::fs::write(path, bootstrap.to_string())
        .map_err(|error| format!("write fixture hooks route override: {error}"))
}

/// Lists [`TASKS`], reads [`GET_TASK`]'s schema and calls it, through gmcp in one session of a
/// full daemon on the native mount with the tool Native, or else on the all-Proxy mount.
fn task_calls(native: bool, proxy_hooks: bool) -> Vec<TaskCall> {
    const HITS: &str = "fixture_native_before_tool_hits";
    let key = format!("{TASKS}:{GET_TASK}");
    let keys = [key.as_str()];
    let native_tools = if native { &keys[..] } else { &[] };
    let harness = Arc::new(GatewayHarness::start_with_native_tools(
        HarnessOptions {
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: native,
            configure: Some(Box::new(move |context| {
                if proxy_hooks {
                    configure_proxy_hooks(context.home)?;
                }
                Ok(())
            })),
            ..HarnessOptions::default()
        },
        native_tools,
    ));
    let gmcp = harness.gmcp_stdio();
    let session = gmcp.bound_session_in("gmcp-stdio-native-tool");
    harness.execute(
        "INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, \
         review_fail_count, seq_num, path_cache, created_at, updated_at) \
         VALUES ($1::text::uuid, $2::text::uuid, $3, 2, 'task', 'pending', 'code', 0, 1, '1', \
         '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z')",
        &[&TASK, &session.credential.project_id, &TASK_TITLE],
    );
    let witness = native && !proxy_hooks;
    if witness {
        crate::mcp_gw2_harness::create_rule(
            &harness,
            "fixture-native-before-tool-hit",
            json!({
                "event": "before_tool",
                "effects": [{
                    "type": "set_variable", "variable": HITS,
                    "value": format!("variables.get('{HITS}', 0) + 1"),
                }],
            }),
        );
    }
    let hits = || {
        harness
            .stored_variable(&session.credential.session_id, HITS)
            .map_or(0, |value| value.as_u64().expect("native hit count"))
    };
    let calls = [
        ("list_tools", json!({"server_name": TASKS})),
        (
            "get_tool_schema",
            json!({"server_name": TASKS, "tool_name": GET_TASK}),
        ),
        (
            "call_tool",
            json!({"server_name": TASKS, "tool_name": GET_TASK, "arguments": {"task_id": TASK}}),
        ),
    ];
    let answered = calls
        .iter()
        .map(|(name, arguments)| {
            let policy_mark = harness.policy_log().len();
            let backend_mark = harness.backend_log().len();
            let before = if witness { hits() } else { 0 };
            let reply = gmcp.call(name, arguments, Some(&session));
            let backend = harness.backend_log().split_off(backend_mark);
            let requests = backend
                .iter()
                .filter(|record| record["event"] == "request")
                .map(|record| {
                    let part = |key: &str| record[key].as_str().expect("a request part").to_owned();
                    format!("{} {}", part("method"), part("path"))
                });
            TaskCall {
                reply,
                requests: call_requests(requests),
                python_runs: backend
                    .iter()
                    .filter(|record| {
                        record["event"] == "internal_call"
                            && record["server_name"] == TASKS
                            && record["tool_name"] == GET_TASK
                    })
                    .count(),
                decided: harness.policy_log()[policy_mark..]
                    .iter()
                    .filter(|record| record["event"] == "op" && record["phase"] == "before")
                    .map(|op| json!([op["server_name"], op["tool_name"]]))
                    .collect(),
                native_hits: if witness {
                    hits()
                        .checked_sub(before)
                        .expect("native counter increased")
                } else {
                    0
                },
            }
        })
        .collect();
    drop(gmcp);
    teardown(harness);
    answered
}

/// On the full daemon a Native tool answers each meta-tool through gmcp as the all-Proxy daemon
/// does. Python runs the tool on the all-Proxy daemon. With the tool Native, Python is asked
/// nothing. Only call_tool runs before-tool policy under either hooks backend.
#[test]
fn a_native_tool_answers_gmcp_as_the_proxy_daemon_does_with_no_python_dispatch() {
    let proxy = task_calls(false, false);
    let native_with_proxy_policy = task_calls(true, true);
    let native = task_calls(true, false);

    // Two equal refusals would also compare equal, so each answer is first a success that names
    // what was asked for.
    let [listed, schema, called] = &proxy[..] else {
        panic!("three calls");
    };
    for call in [listed, schema, called] {
        let result = &call.reply["result"];
        assert_eq!(
            (&result["isError"], &result["structuredContent"]["success"]),
            (&json!(false), &json!(true)),
            "{result}"
        );
    }
    let tools = listed.reply["result"]["structuredContent"]["tools"]
        .as_array()
        .expect("a tool list");
    assert!(
        tools.len() > 1 && tools.iter().any(|tool| tool["name"] == GET_TASK),
        "the list names {GET_TASK} among Python's other tools: {tools:?}"
    );
    assert_eq!(
        schema.reply["result"]["structuredContent"]["tool"]["name"],
        GET_TASK
    );
    let answer = &called.reply["result"]["structuredContent"];
    assert_eq!(
        (&answer["result"]["id"], &answer["result"]["title"]),
        (&json!(TASK), &json!(TASK_TITLE)),
        "the call reads the seeded task: {answer}"
    );
    assert_eq!(native.len(), proxy.len());
    for (native, proxy) in native.iter().zip(&proxy) {
        assert_eq!(native.reply, proxy.reply);
    }

    let requests = |calls: &[TaskCall]| -> Vec<Vec<String>> {
        calls.iter().map(|call| call.requests.clone()).collect()
    };
    assert_eq!(
        requests(&proxy),
        [
            vec![format!("GET /api/mcp/{TASKS}/tools")],
            vec!["POST /api/mcp/tools/schema".to_owned()],
            vec![format!("POST /api/mcp/{TASKS}/tools/{GET_TASK}")],
        ],
        "the all-Proxy daemon relays each call to Python once"
    );
    assert_eq!(
        requests(&native),
        vec![Vec::<String>::new(); native.len()],
        "Python is asked nothing"
    );
    let python_runs =
        |calls: &[TaskCall]| -> Vec<usize> { calls.iter().map(|call| call.python_runs).collect() };
    assert_eq!(python_runs(&proxy), [0, 0, 1], "Python runs the Proxy tool");
    assert_eq!(
        python_runs(&native),
        [0, 0, 0],
        "Python never runs the Native tool"
    );
    let decided: Vec<Vec<Value>> = native_with_proxy_policy
        .into_iter()
        .map(|call| call.decided)
        .collect();
    assert_eq!(
        decided,
        [vec![], vec![], vec![json!([TASKS, GET_TASK])]],
        "with Proxy hooks only call_tool runs a worker before op, once"
    );
    assert!(native.iter().all(|call| call.decided.is_empty()));
    assert_eq!(
        native
            .iter()
            .map(|call| call.native_hits)
            .collect::<Vec<_>>(),
        [0, 0, 1],
        "with Native hooks only call_tool runs the native before rule, once"
    );
}

/// Serves `door` on `listener`, one connection at a time, and notes each request it is sent as
/// `METHOD target`.
async fn serve_door(listener: TcpListener, door: &FrontDoor, sent: &Mutex<Vec<String>>) {
    while let Ok((stream, peer)) = listener.accept().await {
        let service = service_fn(|request: Request<Incoming>| {
            let noted = format!("{} {}", request.method(), request.uri());
            sent.lock().expect("the request log").push(noted);
            async move { Ok::<_, Infallible>(door.handle(request.map(Body::new), peer, false).await) }
        });
        // One request a connection, so an idle one never holds up the next. The connection's
        // own error is gmcp's to report.
        let _ = http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .await;
    }
}

/// What gmcp asks the daemon for its own use around a call: whether it is up, the servers'
/// and the tools' timeouts, and its runtime config (read once, for the handshake bound).
const GMCP_OWN_REQUESTS: [&str; 4] = [
    "GET /api/health",
    "GET /api/mcp/servers",
    "GET /api/mcp/bridge/tool-timeouts",
    "GET /api/runtime/config",
];

/// `requests`, each `METHOD target`, without [`GMCP_OWN_REQUESTS`]: every request made to answer
/// a call, GETs and repeats included.
fn call_requests(requests: impl IntoIterator<Item = String>) -> Vec<String> {
    requests
        .into_iter()
        .filter(|request| !GMCP_OWN_REQUESTS.contains(&request.as_str()))
        .collect()
}

/// Calls meta-tool `name` with `arguments` through one gmcp process against `fixture`'s door,
/// bound to [`AGENT_SESSION`]. Answers gmcp's reply and the [`call_requests`] it sent the door.
async fn gmcp_through(fixture: &Fixture, name: &str, arguments: Value) -> (Value, Vec<String>) {
    let client = tempfile::tempdir().expect("gmcp's directories");
    let (home, checkout) = (client.path().join("home"), client.path().join("project"));
    std::fs::create_dir_all(checkout.join(".gobby")).expect("create the project checkout");
    std::fs::write(
        checkout.join(".gobby").join("project.json"),
        json!({"id": CALLER_PROJECT, "name": "fixture-caller"}).to_string(),
    )
    .expect("write the checkout's project marker");
    let bearer = agent_bearer(&SIGNING_KEY);
    let credential = SessionCredential {
        token: bearer
            .strip_prefix("Bearer ")
            .expect("a bearer credential")
            .to_owned(),
        session_id: AGENT_SESSION.to_owned(),
        project_id: CALLER_PROJECT.to_owned(),
        provider_session_id: String::new(),
    };
    session_credential::store(&home, &[cli_pid_key(std::process::id())], &credential)
        .expect("bind the session credential to this process");

    let listener = bind_loopback(0).await.expect("bind the fixture door");
    let address = local_addr(&listener).expect("the fixture door's address");
    let mut command = stdio_server(
        &gmcp_binary(),
        &home,
        &checkout,
        &format!("http://{address}"),
    );
    command.env("GOBBY_PROJECT_ID", CALLER_PROJECT);
    fixture.context(Ctx::Session(Some(AGENT_SESSION)));
    let called = name.to_owned();
    let exchange = tokio::task::spawn_blocking(move || {
        stdio_exchange(command, &called, &arguments, STDIO_REPLY)
    });
    let sent = Mutex::new(Vec::new());
    let reply = tokio::select! {
        reply = exchange => reply.expect("the gmcp exchange runs"),
        () = serve_door(listener, &fixture.door, &sent) => panic!("the fixture door closed"),
    };
    let reply = reply.unwrap_or_else(|error| panic!("the {name} call: {error}"));
    let sent = sent.into_inner().expect("the request log");
    (reply, call_requests(sent))
}

/// The [`call_requests`] `fixture`'s door relayed to Python's own routes.
fn relayed(fixture: &Fixture) -> Vec<String> {
    let relays = fixture.log.relays().into_iter();
    call_requests(relays.map(|(method, target, _)| format!("{method} {target}")))
}

/// gmcp's three meta-tools reach a Native tool through the native mount's REST routes. Python
/// is asked once for its own list, which the Native entries are laid over, and for no schema
/// and no call; `call_tool` runs one before op.
#[test]
fn the_native_mount_serves_gmcp_a_native_tool_with_no_python_dispatch() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        seed_agent_sessions(&hub.pool, &[AGENT_SESSION])
            .await
            .unwrap();
        let fixture = Fixture::new(&hub).await;
        let list = format!("GET /api/mcp/{NATIVE}/tools");
        // Python knows no Native server, so the Native entries are the whole list.
        fixture.route(
            &list,
            404,
            json!({"detail": {
                "success": false, "error": format!("Unknown MCP server: '{NATIVE}'"),
            }}),
        );
        let listed = gmcp_through(&fixture, "list_tools", json!({"server_name": NATIVE})).await;
        let schema = gmcp_through(
            &fixture,
            "get_tool_schema",
            json!({"server_name": NATIVE, "tool_name": "native_tool"}),
        )
        .await;
        assert_eq!(
            fixture.log.phases(),
            Vec::<String>::new(),
            "discovery runs no op"
        );
        // Discovery still uses the compatibility context endpoint for its leases.
        let discovery_contexts = fixture.log.contexts();
        assert!(
            !discovery_contexts.is_empty(),
            "schema resolves discovery context"
        );
        fixture.decide(allow(
            NATIVE,
            "native_tool",
            json!({"a": 1}),
            json!({"effective_session_id": AGENT_SESSION}),
        ));
        let called = gmcp_through(
            &fixture,
            "call_tool",
            json!({"server_name": NATIVE, "tool_name": "native_tool", "arguments": {"a": 1}}),
        )
        .await;

        let tool = |name: &str| json!({"name": name, "brief": NATIVE_BRIEF});
        assert_eq!(
            listed,
            (
                gmcp_reply(&json!({
                    "success": true,
                    "tools": [tool("native_tool"), tool("large_tool"), tool("failing_tool")],
                    "tool_count": 3,
                })),
                vec![list.clone()]
            )
        );
        assert_eq!(
            schema,
            (
                gmcp_reply(&json!({"success": true, "tool": {
                    "name": "native_tool", "description": NATIVE_BRIEF,
                    "inputSchema": {"type": "object", "properties": {
                        "a": {}, "class": {}, "machine_id": {}, "user_id": {},
                    }},
                }})),
                vec!["POST /api/mcp/tools/schema".to_owned()]
            )
        );
        assert_eq!(
            called,
            (
                // The internal result loses its `"success": true` (tool_execution.py:760), so
                // the REST answer gmcp relays wraps it under `result` (execution.py:80-93).
                gmcp_reply(&json!({"success": true, "result": {"echo": {"a": 1}}})),
                vec![format!("POST /api/mcp/{NATIVE}/tools/native_tool")]
            )
        );
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(AGENT_SESSION.to_owned()),
                Some(DISPATCH_PROJECT.to_owned()),
                json!({"a": 1})
            )],
            "the Native handler ran once"
        );
        assert_eq!(
            fixture.log.contexts(),
            discovery_contexts,
            "the native agent tool call resolves its context locally"
        );
        assert_eq!(fixture.log.phases(), ["before", "after"], "one op a phase");
        assert_eq!(
            (fixture.log.sends(), relayed(&fixture)),
            (vec![], vec![list]),
            "Python is asked for its list once, and no dispatch reaches it"
        );
    });
}

/// The same Native tool's call on the all-Proxy mount is Python's: it is relayed once, and
/// neither the worker nor the Native handler sees it.
#[test]
fn the_proxy_mount_relays_gmcps_call_of_the_same_tool_to_python() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::mounted(&hub, GatewayMount::Proxy).await;
        let call = format!("POST /api/mcp/{NATIVE}/tools/native_tool");
        let called = gmcp_through(
            &fixture,
            "call_tool",
            json!({"server_name": NATIVE, "tool_name": "native_tool", "arguments": {"a": 1}}),
        )
        .await;
        let reply = gmcp_reply(&json!({"relayed": call}));
        assert_eq!(called, (reply, vec![call.clone()]));
        assert_eq!(relayed(&fixture), [call]);
        assert_eq!(fixture.log.handed(), Vec::<Handed>::new());
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
    });
}

/// gmcp sends a wait tool's call to the call route, which names the server and the tool in its
/// body, and the native mount sends it on to Python's endpoint once, decided.
#[test]
fn the_native_mount_takes_gmcps_wait_tool_call_on_the_call_route() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let wait_tool = wait_tool();
        fixture.decide(allow(
            REMOTE,
            &wait_tool,
            json!({}),
            json!({"effective_session_id": AGENT_SESSION, "ticket": TICKET}),
        ));
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, json!({"success": true, "n": 1})));
        let body = json!({"server_name": REMOTE, "tool_name": wait_tool, "arguments": {}});
        let called = gmcp_through(&fixture, "call_tool", body.clone()).await;
        assert_eq!(
            called,
            (
                gmcp_reply(&json!({"success": true, "n": 1})),
                vec!["POST /api/mcp/tools/call".to_owned()]
            )
        );
        let sends = fixture.log.sends();
        assert_eq!(sends.len(), 1, "{sends:?}");
        assert_eq!(sends[0]["body"], body);
        assert_eq!(fixture.log.phases(), ["before", "after"], "one op a phase");
        assert_eq!(relayed(&fixture), Vec::<String>::new());
    });
}
