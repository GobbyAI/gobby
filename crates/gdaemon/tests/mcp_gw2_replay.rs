//! Differential replay of the recorded gateway cases selected by the tool route oracles.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gobby_test_support::full_daemon::SeedContext;
use serde::Deserialize;
use serde_json::Value;

use crate::common::gw2_harness::{GatewayHarness, HarnessOptions, SEED_MACHINE_ID};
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

manifest, group, project, machine_id = sys.argv[1:]
entry = group_startup(group, "gateway", json.loads(Path(manifest).read_text()))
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
from tests.contracts.pilot_replay import OBSERVED_TAG_PREFIX
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.contracts.recorder_v3 import RunDatabase, observe_template

url, ws_port, project, pid, scratch, *paths = sys.argv[1:]
db_url = os.environ["REPLAY_DATABASE_URL"]
run = RunDatabase(urlsplit(db_url).path.lstrip("/"), db_url, os.environ["DATABASE_URL"])
home = Path(os.environ["GOBBY_HOME"])
recorder_home = home.parent / pilot_policy.HOME_NAME
recorder_home.mkdir()
(recorder_home / "bootstrap.yaml").symlink_to(home / "bootstrap.yaml")
daemon = RecorderDaemon(url, int(ws_port), home, Path(project), int(pid))
operator = {"Authorization": "Bearer " + os.environ["REPLAY_OPERATOR_KEY"]}
policy = pilot_policy.load_policy()
for path in paths:
    case = json.loads(Path(path).read_text())
    name = case["name"]
    try:
        actual, tags = observe_template(
            run, daemon, case, operator=operator, scratch=Path(scratch),
            after_pass_observation=policy["after_pass_observation"],
            response_secret_fields=policy["RESPONSE_SECRET_FIELDS"],
        )
        observed = {
            field: [entry["recorded"] for entry in actual.get(field, [])]
            for field in ("db_delta", "side_effects")
        }
        verdict = http_corpus.classify_replay(case, actual["response"], {}, observed=observed)
        expected_tags = sorted(tag for tag in case.get("tags", []) if tag.startswith(OBSERVED_TAG_PREFIX))
        result = {"name": name, "outcome": verdict.outcome, "pointer": verdict.pointer}
        if verdict.outcome != http_corpus.PASSED:
            result.update(recorded=case["response"], actual=actual["response"])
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

fn seed_startup(context: &SeedContext<'_>, group: &str) -> Result<(), String> {
    crate::common::gw2_harness::unseed_echo_server(context)?;
    let output = recorder(
        context.python,
        context.repo_root,
        context.home,
        context.database_url,
        STARTUP,
    )
    .arg(v3_manifest())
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

fn replay_mount(native_mount: bool) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = gobby_test_support::full_daemon::checkout_python(&repo);
    let base_database = std::env::var("DATABASE_URL").expect("the isolated test hub URL");
    let known_bad: Vec<Value> = serde_json::from_str(include_str!("fixtures/gw2/known_bad.json"))
        .expect("the known-bad ledger is JSON");
    assert!(known_bad.is_empty(), "the known-bad ledger is empty");
    let scratch = tempfile::tempdir().expect("a replay scratch directory");
    let mut differences = Vec::new();
    for (group, cases) in case_groups(&v3_manifest()) {
        let expected: BTreeSet<_> = cases.iter().map(|(name, _)| name.as_str()).collect();
        let daemon = GatewayHarness::start(HarnessOptions {
            native_mount,
            configure: Some(Box::new(move |context| seed_startup(context, &group))),
            ..HarnessOptions::default()
        });
        let (url, ws_port, home, project, pid) = daemon.replay_target();
        let output = recorder(&python, &repo, &home, daemon.database_url(), REPLAY)
            .env("DATABASE_URL", &base_database)
            .env("REPLAY_OPERATOR_KEY", daemon.operator_key())
            .arg(url)
            .arg(ws_port.to_string())
            .arg(project)
            .arg(pid.to_string())
            .arg(scratch.path())
            .args(cases.iter().map(|(_, path)| path))
            .output()
            .expect("launch the gateway recorder");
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
                println!("replayed {name}");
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
}

#[test]
fn recorded_gateway_cases_replay_on_the_default_mount() {
    replay_mount(false);
}

#[test]
fn recorded_gateway_cases_replay_on_the_native_mount_with_proxy_tools() {
    replay_mount(true);
}

#[tokio::test]
async fn fixture_replay_dispatches_on_the_native_table() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gobby_core::family::{ConfigEpoch, Extensions};
    use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
    use gobby_daemon::front_door::routes::FAMILIES;
    use gobby_daemon::mcp::intercept::NativeTools;
    use gobby_daemon::mcp::surface::GatewayMount;
    use serde_json::json;

    use crate::http_replay::corpus::Kind;
    use crate::http_replay::{
        Door, Presents, Replay, Transports, classify, no_waivers, observe_on, open_window,
    };
    use crate::mcp_intercept::{CALLER_REF, FixtureSessions};
    use crate::mcp_runtime::{ContextHandles, no_node_name};

    struct Echo(Arc<AtomicUsize>);

    impl ToolFamily for Echo {
        fn server(&self) -> ToolServer {
            let calls = Arc::clone(&self.0);
            ToolServer::new(
                "replay-fixture",
                "Replay fixture",
                vec![ToolDefinition::new(
                    "echo",
                    "Echo a value",
                    move |_: ToolContext, arguments: Value| {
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
    extensions.insert(tools);
    let mount = GatewayMount::Native;
    let context = ContextHandles::new(None, ConfigEpoch::unpublished())
        .install(extensions, mount, no_node_name())
        .await;
    let door = Door {
        families: mount.families(FAMILIES),
        context: Some(Arc::new(context)),
        presents: Presents::ReplayKey,
    };
    let case = Case {
        schema_version: 3,
        kind: Kind::Mcp,
        name: "replay_fixture_echo".into(),
        family: "gateway".into(),
        backend: "up".into(),
        target: "front_door".into(),
        ledger_key: None,
        request: None,
        invocation: Some(json!({
            "transport": "http", "tool": "call_tool",
            "arguments": {
                "server_name": "replay-fixture", "tool_name": "echo",
                "arguments": {"text": "fixture"}, "session_id": CALLER_REF,
            },
        })),
        response: Some(json!({"jsonrpc": "2.0", "id": 2, "result": {
            "content": [{"type": "text", "text": "{\n  \"echo\": \"fixture\"\n}"}],
            "isError": false,
        }})),
        cli_seed: Vec::new(),
        db_delta: Vec::new(),
        side_effects: Vec::new(),
        cors_headers: false,
        platform_http: false,
        normalizers: serde_json::Map::new(),
        mask: json!([]),
        waiver: None,
        native_response: None,
        b64json_answers: Vec::new(),
    };
    let home = tempfile::tempdir().expect("a fixture replay home");
    let window = open_window();
    let answer = observe_on(&case, home.path(), &window, &Transports::recorded(), &door).await;
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "the Native fixture case dispatches once"
    );
    let answer = answer.expect("the Native fixture answers");
    assert!(matches!(
        classify(&case, &no_waivers(), &answer, &window),
        Ok(Replay::Match)
    ));
}

fn native_fixture_table(
    registry: &gobby_core::mcp::ToolRegistry,
) -> gobby_daemon::mcp::routing::BackendTable {
    gobby_daemon::mcp::routing::BackendTable::compiled_default(registry)
}
