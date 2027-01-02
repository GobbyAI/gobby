//! Differential replay of the recorded gateway cases selected by the tool route oracles.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gobby_test_support::full_daemon::SeedContext;
use serde::Deserialize;
use serde_json::Value;

#[cfg(unix)]
use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, NATIVE_EXTERNAL_FIXTURE, POLICY_PROBE_BOOTSTRAP,
    SEED_MACHINE_ID,
};
use crate::http_replay::corpus::{Case, load_manifest};
use crate::http_replay::v3_manifest;

const PILOT_POLICY: &str = include_str!("../../../tests/contracts/pilot_policy.json");

#[derive(Deserialize)]
struct PilotPolicy {
    gateway_cases: Vec<PilotCase>,
}

#[derive(Deserialize)]
struct PilotCase {
    row: String,
    case: String,
}

fn oracle_rows() -> BTreeSet<String> {
    let mut rows = BTreeSet::new();
    for (prefix, last) in [("R3", 2), ("R4", 3), ("R5", 5), ("R6", 10), ("R7", 12)] {
        rows.extend((1..=last).map(|index| format!("{prefix}-{index}")));
    }
    rows.extend((8..=20).map(|index| format!("M1-{index}")));
    rows.extend(
        [
            "M1-2", "M1-3", "M1-4", "M1-5", "B-1a", "B-1b", "B-3", "B-5", "L4", "L5", "L6", "E-1",
            "E-2", "E-3", "E-4", "E-8", "P-1",
        ]
        .map(str::to_owned),
    );
    rows
}

fn recorded_cases(manifest: &Path) -> Vec<Case> {
    let policy: PilotPolicy = serde_json::from_str(PILOT_POLICY).expect("the pilot policy is JSON");
    let mut inventory: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for PilotCase { row, case } in policy.gateway_cases {
        inventory.entry(row).or_default().push(case);
    }
    let mut missing = Vec::new();
    let mut selected = BTreeMap::new();
    for row in oracle_rows() {
        match inventory.remove(&row) {
            Some(cases) => selected.extend(cases.into_iter().map(|name| (name, row.clone()))),
            None => missing.push(row),
        }
    }
    let cases = load_manifest(manifest)
        .expect("the v3 corpus manifest")
        .into_iter()
        .filter(|case| selected.remove(&case.name).is_some())
        .collect();
    missing.extend(
        selected
            .into_iter()
            .map(|(name, row)| format!("{row}: {name}")),
    );
    assert!(
        missing.is_empty(),
        "missing gateway recordings: {missing:?}"
    );
    cases
}

#[test]
fn each_gateway_oracle_row_has_a_recording() {
    assert!(!recorded_cases(&v3_manifest()).is_empty());
}

const STARTUP: &str = r#"
import json
import os
import sys
from pathlib import Path

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.pilot_replay import group_startup
from tests.contracts.recorder_v3_startup import apply_family_startup

manifest, family, group, project, machine_id = sys.argv[1:]
entry = group_startup(group, family, json.loads(Path(manifest).read_text()))
apply_family_startup(
    entry,
    database=PostgresHubDatabase(os.environ["REPLAY_DATABASE_URL"]),
    home=Path(os.environ["GOBBY_HOME"]),
    project_root=Path(project),
    machine_id=machine_id,
)
"#;

const REPLAY: &str = r#"
import json
import os
import sys
import traceback
from pathlib import Path
from urllib.parse import urlsplit

from tests.contracts import http_corpus, pilot_policy
from tests.contracts.pilot_replay import OBSERVED_TAG_PREFIX, group_startup
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3 import RunDatabase, observe_template

url, ws_port, project, pid, scratch, manifest, family, expectation, *paths = sys.argv[1:]
manifest = json.loads(Path(manifest).read_text())
db_url = os.environ["REPLAY_DATABASE_URL"]
run = RunDatabase(urlsplit(db_url).path.lstrip("/"), db_url, os.environ["DATABASE_URL"])
home = Path(os.environ["GOBBY_HOME"])
recorder_home = home.parent / pilot_policy.HOME_NAME
recorder_home.mkdir()
(recorder_home / "bootstrap.yaml").symlink_to(home / "bootstrap.yaml")
operator = {"Authorization": "Bearer " + os.environ["REPLAY_OPERATOR_KEY"]}
policy = pilot_policy.load_policy()
for path in paths:
    case = json.loads(Path(path).read_text())
    name = case["name"]
    try:
        group = f"own:{name}" if case.get("daemon") == "own" else family
        if case.get("daemon") != "own" and case.get("group"):
            group = f'{family}/{case["group"]}'
        startup = group_startup(group, family, manifest) or {}
        daemon = RecorderDaemon(
            url, int(ws_port), home, Path(project), int(pid),
            git_histories=startup.get("git_histories", {}),
        )
        template = case
        if expectation == "default-root":
            # Keep the recorded seed and call. The empty window has no message IDs to normalize.
            empty_window = {"messages": [], "total_count": 0, "returned_count": 0}
            template = dict(case, normalizers={}, response={"success": True, "result": empty_window})
        actual, tags = observe_template(
            run, daemon, template, operator=operator, scratch=Path(scratch),
            after_pass_observation=policy["after_pass_observation"],
            response_secret_fields=policy["RESPONSE_SECRET_FIELDS"],
        )
        observed = {
            field: [entry["recorded"] for entry in actual.get(field, [])]
            for field in ("db_delta", "side_effects")
        }
        expected_tags = sorted(tag for tag in case.get("tags", []) if tag.startswith(OBSERVED_TAG_PREFIX))
        response = actual["response"]
        if expectation == "default-root":
            window = response.get("result", {})
            empty = response.get("success") is True and all(
                window.get(key) == value for key, value in empty_window.items()
            )
            result = {"name": name, "outcome": "Passed" if empty else "unexpected default-root response"}
            if not empty:
                result["actual"] = response
        else:
            verdict = http_corpus.classify_replay(case, response, {}, observed=observed)
            result = {"name": name, "outcome": verdict.outcome, "pointer": verdict.pointer}
            if verdict.outcome != http_corpus.PASSED:
                result.update(recorded=case["response"], actual=response)
                if (verdict.pointer or "").startswith("/db_delta/"):
                    result.update(recorded_delta=case["db_delta"], actual_delta=observed["db_delta"])
        if sorted(tags) != expected_tags:
            result.update(outcome="observed tags differ", expected_tags=expected_tags, actual_tags=tags)
    except Exception as error:
        frames = traceback.extract_tb(error.__traceback__)
        result = {
            "name": name,
            "outcome": type(error).__name__,
            "trace": [f"{Path(frame.filename).name}:{frame.lineno} {frame.name}" for frame in frames],
        }
    print("GW2_REPLAY " + json.dumps(result), flush=True)
"#;

#[cfg(unix)]
fn recorder(python: &Path, repo: &Path, home: &Path, database: &str, script: &str) -> Command {
    let mut command = Command::new(python);
    command
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PYTHONPATH", repo.join("src"))
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("REPLAY_DATABASE_URL", database)
        .arg("-c")
        .arg(script);
    command
}

#[cfg(unix)]
fn seed_startup(context: &SeedContext<'_>, family: &str, group: &str) -> Result<(), String> {
    crate::common::gw2_harness::unseed_echo_server(context)?;
    let output = recorder(
        context.python,
        context.repo_root,
        context.home,
        context.database_url,
        STARTUP,
    )
    .arg(v3_manifest())
    .arg(family)
    .arg(group)
    .arg(context.project_dir)
    .arg(SEED_MACHINE_ID)
    .output()
    .map_err(|error| format!("launch the gateway startup: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("gateway startup exited with {}", output.status))
    }
}

#[cfg(unix)]
fn case_groups(manifest: &Path) -> BTreeMap<String, Vec<(String, PathBuf)>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for case in recorded_cases(manifest) {
        let path = manifest.with_file_name(format!("{}.json", case.name));
        let value: Value = serde_json::from_slice(&fs::read(&path).expect("read the recording"))
            .expect("the recording is JSON");
        let group = if value["daemon"] == "own" {
            format!("own:{}", case.name)
        } else if let Some(group) = value["group"].as_str() {
            format!("{}/{group}", case.family)
        } else {
            case.family
        };
        groups.entry(group).or_default().push((case.name, path));
    }
    groups
}

/// Prints why the daemon activated no agent, before its home is removed: the stored state shows
/// only that the activation is missing. Each line carries a session id and a kind. Every other
/// line that names one of `sessions` is printed too.
#[cfg(unix)]
pub(crate) fn print_daemon_log(home: &Path, sessions: &[String]) {
    for entry in fs::read_dir(home.join("logs")).expect("read the daemon's log folder") {
        let path = entry.expect("read a log entry").path();
        if !path.is_file() {
            continue;
        }
        let log = fs::read(&path).expect("read a daemon log");
        for line in String::from_utf8_lossy(&log).lines().filter(|line| {
            line.contains("Session activation")
                || line.contains("rule template failed")
                || sessions.iter().any(|session| line.contains(session))
        }) {
            println!("daemon log: {line}");
        }
    }
}

#[cfg(unix)]
fn replay_mount(native_mount: bool) -> usize {
    let groups = case_groups(&v3_manifest())
        .into_iter()
        .map(|(group, cases)| {
            let options = HarnessOptions {
                native_mount,
                configure: Some(Box::new(move |context| {
                    seed_startup(context, "gateway", &group)
                })),
                ..HarnessOptions::default()
            };
            (options, cases)
        });
    // The native mount serves external servers itself, which needs the fixture's watchdog host
    // and server log. The key names no tool, so the `gobby-*` tools keep their backends.
    let selection: &[&str] = if native_mount {
        &[NATIVE_EXTERNAL_FIXTURE]
    } else {
        &[]
    };
    replay_groups("gateway", groups, selection, false)
}

#[cfg(unix)]
fn replay_groups(
    family: &str,
    groups: impl IntoIterator<Item = (HarnessOptions, Vec<(String, PathBuf)>)>,
    native_tools: &[&str],
    default_transcript_root: bool,
) -> usize {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = gobby_test_support::full_daemon::checkout_python(&repo);
    let base_database = std::env::var("DATABASE_URL").expect("the isolated test hub URL");
    let known_bad: Vec<Value> = serde_json::from_str(include_str!("fixtures/gw2/known_bad.json"))
        .expect("the known-bad ledger is JSON");
    assert!(known_bad.is_empty(), "the known-bad ledger is empty");
    let scratch = tempfile::tempdir().expect("a replay scratch directory");
    let mut differences = Vec::new();
    let mut compared = 0;
    for (options, cases) in groups {
        let expected: BTreeSet<_> = cases.iter().map(|(name, _)| name.as_str()).collect();
        let daemon = GatewayHarness::start_with_native_tools(options, native_tools);
        let (url, ws_port, home, project, pid) = daemon.replay_target();
        let output = recorder(&python, &repo, &home, daemon.database_url(), REPLAY)
            .env("DATABASE_URL", &base_database)
            .env("REPLAY_OPERATOR_KEY", daemon.operator_key())
            .arg(url)
            .arg(ws_port.to_string())
            .arg(project)
            .arg(pid.to_string())
            .arg(scratch.path())
            .arg(v3_manifest())
            .arg(family)
            .arg(if default_transcript_root {
                "default-root"
            } else {
                "recorded"
            })
            .args(cases.iter().map(|(_, path)| path))
            .output()
            .expect("launch the gateway recorder");
        print_daemon_log(&home, &[]);
        if !native_tools.is_empty() && native_tools != [NATIVE_EXTERNAL_FIXTURE] {
            differences.extend(session_replay_route_differences(&daemon, native_tools));
        }
        daemon.teardown();
        assert!(
            output.status.success(),
            "replay exited with {} for {expected:?}",
            output.status
        );
        let stdout = String::from_utf8(output.stdout).expect("the recorder prints UTF-8");
        let mut names = BTreeSet::new();
        for line in stdout
            .lines()
            .filter_map(|line| line.strip_prefix("GW2_REPLAY "))
        {
            let verdict: Value = serde_json::from_str(line).expect("each replay verdict is JSON");
            let name = verdict["name"]
                .as_str()
                .expect("the verdict names its case");
            assert!(
                names.insert(name.to_owned()),
                "duplicate verdict for {name}"
            );
            if verdict["outcome"] == "Passed" {
                compared += 1;
                if default_transcript_root {
                    println!("replayed {name} with the default transcript root");
                } else {
                    println!("replayed {name}");
                }
            } else {
                differences.push(verdict);
            }
        }
        assert_eq!(
            names.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            expected
        );
    }
    assert!(
        differences.is_empty(),
        "gateway replay differences: {differences:#?}"
    );
    compared
}

#[cfg(unix)]
fn session_replay_route_differences(daemon: &GatewayHarness, native_tools: &[&str]) -> Vec<Value> {
    use serde_json::json;

    let mut differences = Vec::new();
    let compat_calls = daemon
        .policy_log()
        .iter()
        .filter(|event| event["event"] == "call_request")
        .count();
    if compat_calls != 0 {
        differences.push(json!({"unexpected_python_compat_calls": compat_calls}));
    }
    // Keep a Python call on the same server as a positive control for the probe.
    let control = "/api/mcp/gobby-sessions/tools/query_readonly";
    let (status, reply) = daemon.request(
        "POST",
        control,
        json!({"Authorization": format!("Bearer {}", daemon.operator_key())}),
        json!({"sql": "SELECT 1 AS one"}),
    );
    let backend = daemon.backend_log();
    let control_ran_in_python = backend.iter().any(|event| {
        event["event"] == "internal_call"
            && event["server_name"] == "gobby-sessions"
            && event["tool_name"] == "query_readonly"
    });
    if status != 200 || reply["result"]["rows"] != json!([{"one": 1}]) || !control_ran_in_python {
        differences.push(
            json!({"python_control": {"status": status, "response": reply,
            "ran_in_python": control_ran_in_python}}),
        );
    }
    for key in native_tools {
        let (server, tool) = key.split_once(':').expect("a server:tool key");
        let path = format!("/api/mcp/{server}/tools/{tool}");
        if backend.iter().any(|event| {
            event["path"] == path || (event["server_name"] == server && event["tool_name"] == tool)
        }) {
            differences.push(json!({"reached_python_backend": key}));
        }
    }
    differences
}

#[cfg(unix)]
fn session_replay_options(allow_fixture_transcripts: bool) -> HarnessOptions {
    HarnessOptions {
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        configure: Some(Box::new(move |context| {
            seed_startup(context, "sessions_mcp", "sessions_mcp")?;
            if allow_fixture_transcripts {
                let run_root = context.home.parent().ok_or("isolated run directory")?;
                let root = run_root.join(".gobby-home/projects");
                let value = serde_json::to_string(&root).map_err(|error| error.to_string())?;
                let mut admin =
                    gobby_core::postgres::connect_readwrite_without_grant(context.database_url)
                        .map_err(|error| error.to_string())?;
                admin
                    .execute(
                        "INSERT INTO config_store (key, value) \
                         VALUES ('session_lifecycle.claude_transcript_dir', $1)",
                        &[&value],
                    )
                    .map_err(|error| format!("seed the fixture transcript root: {error}"))?;
            }
            Ok(())
        })),
        ..HarnessOptions::default()
    }
}

#[cfg(unix)]
#[test]
fn recorded_session_tools_replay_on_the_native_mount() {
    let suffixes = [
        "commits_time_bounds",
        "feedback_operator",
        "get_current_session_unknown",
        "get_session_unknown",
        "list_sessions_unknown_parameter",
        "mark_loop_complete_unknown",
        "messages",
        "messages_unknown",
        "register",
        "register_unknown_parent",
        "release_hold",
        "release_hold_no_caller",
        "restore_transcript_no_archive",
        "restore_transcript_unknown",
        "search_messages",
        "search_messages_bad_cursor",
        "session_stats",
        "session_stats_unknown_parameter",
        "transcript_status_unknown",
        "usage_breakdown",
        "usage_breakdown_unknown_parameter",
    ];
    let corpus = v3_manifest();
    let mut tools = BTreeSet::new();
    let cases = suffixes
        .into_iter()
        .map(|suffix| {
            let name = format!("sessions_mcp_{suffix}");
            let path = corpus.with_file_name(format!("{name}.json"));
            let case: Value = serde_json::from_slice(&fs::read(&path).expect("read the recording"))
                .expect("the recording is JSON");
            assert_eq!(case["invocation"]["server"], "gobby-sessions");
            let tool = case["invocation"]["tool"].as_str().expect("recorded tool");
            tools.insert(format!("gobby-sessions:{tool}"));
            (name, path)
        })
        .collect();
    let tools: Vec<_> = tools.iter().map(String::as_str).collect();
    assert_eq!(
        replay_groups(
            "sessions_mcp",
            [(session_replay_options(true), cases)],
            &tools,
            false,
        ),
        suffixes.len()
    );
    let name = "sessions_mcp_messages".to_owned();
    let path = corpus.with_file_name(format!("{name}.json"));
    assert_eq!(
        replay_groups(
            "sessions_mcp",
            [(session_replay_options(false), vec![(name, path)])],
            &tools,
            true,
        ),
        1
    );
}

#[test]
#[cfg(unix)]
fn recorded_gateway_cases_replay_on_the_proxy_mount() {
    let expected = recorded_cases(&v3_manifest()).len();
    assert_eq!(replay_mount(false), expected);
}

#[test]
#[cfg(unix)]
fn recorded_gateway_cases_replay_on_the_native_mount_with_proxy_tools() {
    let expected = recorded_cases(&v3_manifest()).len();
    assert_eq!(replay_mount(true), expected);
}

#[tokio::test]
#[cfg(unix)]
async fn fixture_replay_dispatches_on_the_native_table() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gobby_core::family::{ConfigEpoch, Extensions};
    use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
    use gobby_daemon::front_door::routes::FAMILIES;
    use gobby_daemon::mcp::intercept::NativeTools;
    use gobby_daemon::mcp::surface::GatewayMount;
    use serde_json::json;

    use crate::common::fixture_args::fixture_args;
    use crate::http_replay::mcp_session::{session_call_as, session_door, stub_answer};
    use crate::http_replay::{Door, Presents};
    use crate::mcp_intercept::{CALLER_REF, FixtureSessions};
    use crate::mcp_runtime::{ContextHandles, no_node_name};

    struct Echo(Arc<AtomicUsize>);

    fixture_args!(EchoArgs { "text" });

    impl ToolFamily for Echo {
        fn server(&self) -> ToolServer {
            let calls = Arc::clone(&self.0);
            ToolServer::new(
                "replay-fixture",
                "Replay fixture",
                vec![ToolDefinition::new(
                    "echo",
                    "Echo a value",
                    move |_: ToolContext, EchoArgs(arguments)| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        async move { Ok(json!({"echo": arguments["text"]})) }
                    },
                )],
            )
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let registry = ToolRegistry::new(vec![Box::new(Echo(Arc::clone(&calls)))])
        .expect("the fixture registry composes");
    let table = native_fixture_table(&registry);
    let tools = NativeTools::new(registry, table, Arc::new(FixtureSessions));
    let mut extensions = Extensions::new();
    extensions.insert(Arc::new(FixturePing) as Arc<dyn gobby_core::admission::InternalCall>);
    extensions.insert(tools);
    let mount = GatewayMount::Native;
    let (_status, backend) =
        tokio::sync::watch::channel(gobby_core::family::BackendStatus::Starting { pid: 100 });
    let context = ContextHandles::new(Some(backend), ConfigEpoch::unpublished())
        .install(extensions, mount, no_node_name())
        .await;
    let door = Door {
        families: mount.families(FAMILIES),
        context: Some(Arc::new(context)),
        presents: Presents::ReplayKey,
    };
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the fixture relay");
    let target = backend.local_addr().expect("the relay address");
    let relay = axum::Router::new().route(
        "/mcp",
        axum::routing::post(
            |headers: axum::http::HeaderMap, body: bytes::Bytes| async move {
                let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
                let message = serde_json::from_slice(&body).expect("the fixture request is JSON");
                let unexpected = json!({"jsonrpc": "2.0", "id": 2, "error": {
                    "code": -32601, "message": "fixture call reached the relay"
                }});
                stub_answer(
                    &message,
                    header("authorization"),
                    header("mcp-session-id"),
                    &unexpected,
                )
                .map(axum::body::Body::new)
            },
        ),
    );
    let relay_task = tokio::spawn(async move { axum::serve(backend, relay).await });
    let home = tempfile::tempdir().expect("a fixture replay home");
    let (addr, door_task) = session_door(&door, target, home.path()).await;
    let invocation = json!({
        "tool": "call_tool",
        "arguments": {
            "server_name": "replay-fixture", "tool_name": "echo",
            "arguments": {"text": "fixture"}, "session_id": CALLER_REF,
        },
    });
    let answer = session_call_as(addr, &addr.to_string(), &invocation).await;
    door_task.abort();
    relay_task.abort();
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "the Native fixture case dispatches once: {answer:?}"
    );
    assert_eq!(
        answer.expect("the Native fixture answers"),
        json!({"jsonrpc": "2.0", "id": 2, "result": {
            "content": [{"type": "text", "text": "{\n  \"echo\": \"fixture\"\n}"}],
            "isError": false,
        }})
    );
}

#[cfg(unix)]
fn native_fixture_table(
    registry: &gobby_core::mcp::ToolRegistry,
) -> gobby_daemon::mcp::routing::BackendTable {
    use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};

    let entries = registry.servers().flat_map(|(server, _)| {
        registry
            .tools(server)
            .map(move |tool| (ToolKey::new(server, tool.name()), Backend::Native))
    });
    BackendTable::new(entries, Some(std::sync::Arc::new(FixturePolicy)))
        .expect("the Native fixture table binds a policy")
}

#[cfg(unix)]
struct FixturePolicy;

#[cfg(unix)]
impl gobby_daemon::mcp::dispatch::PreDispatch for FixturePolicy {
    fn deadline(&self) -> std::time::Duration {
        gobby_daemon::mcp::preflight::PREFLIGHT_TIMEOUT
    }

    fn before<'a>(
        &'a self,
        _: &'a gobby_daemon::mcp::dispatch::CallContext,
        _: &'a gobby_daemon::mcp::dispatch::CanonicalCall,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<
            gobby_daemon::mcp::dispatch::PolicyOutcome,
            gobby_daemon::mcp::dispatch::PolicyError,
        >,
    > {
        Box::pin(async { Ok(gobby_daemon::mcp::dispatch::PolicyOutcome::Allow) })
    }
}

#[cfg(unix)]
struct FixturePing;

#[cfg(unix)]
impl gobby_core::admission::InternalCall for FixturePing {
    fn forward<'a>(
        &'a self,
        _: &'a axum::http::request::Parts,
        outbound: gobby_core::admission::OutboundRequest,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<axum::http::Response<axum::body::Body>, gobby_core::admission::InternalCallError>,
    > {
        use axum::body::Body;
        use axum::http::Response;
        use http_body_util::BodyExt;
        use serde_json::json;

        Box::pin(async move {
            let body = outbound
                .body
                .collect()
                .await
                .expect("read the fixture ping")
                .to_bytes();
            let message: Value = serde_json::from_slice(&body).expect("the fixture ping is JSON");
            assert_eq!(message["method"], "ping");
            let reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": {}});
            Ok(Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(Body::from(reply.to_string()))
                .expect("build the fixture ping answer"))
        })
    }
}
