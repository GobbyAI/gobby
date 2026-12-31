//! A spawned agent's own token through the full daemon: the native spawn issues it, and the
//! launched CLI presents it itself. Only Codex is a stand-in, a shell script on the daemon's
//! PATH. The token stays between the grant file and the request header: no file, output or
//! assertion holds it.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::time::{Duration, Instant};

use gobby_core::session_credential::SessionCredential;
use gobby_test_support::credentials::write_capability_signing_key;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, RECORDING_SERVER, RECORDING_TOOL,
    SEED_MACHINE_ID, SEED_PROJECT_ID, seed_recording_server,
};
use crate::mcp_gw2_agent::{CALL_PATH, assert_completed, poll_fixture, post};

const AGENT: &str = "synthetic-token-holder";
/// Another active session of the same project.
const BYSTANDER: &str = "97000000-0000-4000-8000-0000000000a1";
/// Another machine of the same owner, which no node connects.
const OTHER_MACHINE: &str = "21000000-0000-4000-8000-0000000000b2";
/// What the stand-in sends: once as another session, then as its own.
const FOREIGN: &str = "called as another session";
const OWN: &str = "called as the spawned session";
/// The launch passes the sandbox and a real terminal host first.
const LAUNCHED: Duration = Duration::from_secs(120);

/// Reads its token from the grant the launch names and calls the recording tool twice. `curl`
/// takes the token on standard input, so no argument list holds it. Each answer is written
/// under another name first, so a reader never sees half of one.
fn stand_in() -> String {
    format!(
        r#"#!/bin/sh
token=$(/usr/bin/sed -n 's/.*"managed_api_token":"\([^"]*\)".*/\1/p' \
  "$GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
call() {{
  printf 'Authorization: Bearer %s\n' "$token" | /usr/bin/curl -s -m 60 \
    -H @- -H 'Content-Type: application/json' \
    -H "X-Gobby-Caller-Project-Id: $GOBBY_PROJECT_ID" \
    -H "X-Gobby-Agent-Run-Id: $GOBBY_AGENT_RUN_ID" \
    -H "X-Gobby-Session-Id: $2" \
    -d "{{\"server_name\":\"{RECORDING_SERVER}\",\"tool_name\":\"{RECORDING_TOOL}\",\"arguments\":{{\"payload\":\"$3\"}}}}" \
    -o "$1.body" -w '%{{http_code}}' "$GOBBY_DAEMON_URL{CALL_PATH}" > "$1.part"
  /bin/mv "$1.part" "$1.status"
}}
call foreign '{BYSTANDER}' '{FOREIGN}'
call own "$GOBBY_SESSION_ID" '{OWN}'
exec /bin/sleep 300
"#
    )
}

/// The directory ahead of the daemon's PATH: the stand-in, and the host's own `node`, which
/// runs the sandbox.
fn programs() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a directory for the programs");
    let codex = dir.path().join("codex");
    fs::write(&codex, stand_in()).expect("write the stand-in");
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).expect("make it executable");
    let path = std::env::var_os("PATH").expect("a PATH");
    let node = std::env::split_paths(&path)
        .map(|entry| entry.join("node"))
        .find(|node| node.is_file())
        .expect("the sandbox needs node on PATH");
    symlink(node, dir.path().join("node")).expect("link node");
    dir
}

/// The HTTP status and the body of the stand-in's call `name`.
fn answer(project: &Path, name: &str) -> (u16, Value) {
    let status = poll_fixture(Instant::now() + LAUNCHED, || {
        fs::read_to_string(project.join(format!("{name}.status"))).ok()
    })
    .unwrap_or_else(|| panic!("the spawned CLI got no answer to its {name} call"));
    let body = fs::read_to_string(project.join(format!("{name}.body"))).unwrap_or_default();
    (
        status.parse().expect("an HTTP status"),
        serde_json::from_str(&body).unwrap_or(Value::Null),
    )
}

/// The reason of each refused spawn activation in the daemon log, and nothing else of it.
fn activation_refusals(home: &Path) -> Vec<String> {
    fs::read_to_string(home.join("logs/daemon.log"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("Native spawn host unavailable"))
        .filter_map(|line| line.split("reason=").nth(1)?.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

const MASK: &str = "[masked]";

/// The answer without the value of any field that names a token, key or secret.
fn masked(answer: &Value) -> Value {
    match answer {
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| {
                let lower = name.to_ascii_lowercase();
                let secret = ["token", "key", "secret"]
                    .iter()
                    .any(|word| lower.contains(word));
                let shown = if secret { MASK.into() } else { masked(value) };
                (name.clone(), shown)
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(masked).collect(),
        other => other.clone(),
    }
}

/// A standalone daemon with native spawn, the recording server and one agent definition.
fn spawning_daemon(programs: &Path) -> GatewayHarness {
    let daemon = GatewayHarness::start_with_programs(
        HarnessOptions {
            configure: Some(Box::new(|context| {
                write_capability_signing_key(context.home, b"spawned-session-own-token-key-32")
                    .map_err(|error| format!("write the signing key: {error}"))?;
                seed_recording_server(context)
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &["gobby-agents:spawn_agent"],
        programs,
    );
    daemon.execute(
        "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
         VALUES (gen_random_uuid(), $1, true, $2::text::jsonb, 'custom')",
        &[
            &AGENT,
            &json!({
                "name": AGENT,
                "surfaces": ["spawn"],
                "provider": "codex",
                "model": "synthetic-model",
                "prompts": {"agent": "Synthetic agent."},
                "workflows": {"rule_selectors": {}},
            })
            .to_string(),
        ],
    );
    daemon
}

/// The answer to `parent`'s spawn, on `machine` if it names one, once native spawn is up.
fn spawn(
    daemon: &GatewayHarness,
    parent: &SessionCredential,
    machine: Option<&str>,
) -> (u16, Value) {
    let headers = [
        ("authorization", format!("Bearer {}", parent.token)),
        ("x-gobby-caller-project-id", parent.project_id.clone()),
        ("x-gobby-session-id", parent.session_id.clone()),
    ];
    let mut request = json!({
        "server_name": "gobby-agents",
        "tool_name": "spawn_agent",
        "arguments": {
            "agent": AGENT,
            "prompt": "Synthetic prompt.",
            "parent_session_id": parent.session_id,
        },
    });
    if let Some(machine) = machine {
        request["arguments"]["machine"] = json!(machine);
    }
    // The harness is ready once the worker is attached; the spawn host is published later.
    poll_fixture(Instant::now() + LAUNCHED, || {
        let answer = post(daemon, CALL_PATH, &headers, &request);
        if answer.1["error_code"] != "native_spawn_unavailable" {
            return Some(answer);
        }
        let reasons = activation_refusals(&daemon.gobby_home());
        assert!(
            reasons.is_empty(),
            "the daemon refused native spawn: {reasons:?}"
        );
        None
    })
    .expect("native spawn stays unavailable and the daemon logged no reason")
}

/// Without a hub there are no connected nodes: a run for another machine is refused as Python
/// refuses it, and never starts here instead.
#[test]
fn a_standalone_daemon_refuses_a_run_for_another_machine() {
    let programs = programs();
    let daemon = spawning_daemon(programs.path());
    // Everything but the live channel is in place: the owner's machine, with the checkout.
    let machines = daemon.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         SELECT $1::text::uuid, 'synthetic-other-machine', owner_user_id
         FROM machines WHERE id = $2::text::uuid",
        &[&OTHER_MACHINE, &SEED_MACHINE_ID],
    );
    let checkouts = daemon.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         SELECT $1::text::uuid, project_id, root_path FROM project_checkouts
         WHERE project_id = $2::text::uuid AND machine_id = $3::text::uuid",
        &[&OTHER_MACHINE, &SEED_PROJECT_ID, &SEED_MACHINE_ID],
    );
    assert_eq!((machines, checkouts), (1, 1), "the seed has both rows");

    let parent = daemon.session_credential(SEED_PROJECT_ID);
    let (_, refused) = spawn(&daemon, &parent, Some(OTHER_MACHINE));
    let shown = masked(&refused).to_string().replace(&parent.token, MASK);
    assert_eq!(refused["result"]["success"], false, "it answered {shown}");
    assert_eq!(
        refused["result"]["error_code"], "node_offline",
        "it answered {shown}"
    );
    let runs = daemon.query(
        "SELECT id::text FROM agent_runs WHERE parent_session_id = $1::text::uuid",
        &[&parent.session_id],
    );
    assert!(runs.is_empty(), "the refused spawn stored a run");
    daemon.teardown();
}

#[test]
fn a_spawned_session_calls_a_tool_with_its_own_token() {
    let programs = programs();
    let daemon = spawning_daemon(programs.path());
    daemon.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                               agent_depth)
         VALUES ($1::text::uuid, 'token-bystander', $2::text::uuid, 'codex', $3::text::uuid,
                 'active', 0)",
        &[&BYSTANDER, &SEED_MACHINE_ID, &SEED_PROJECT_ID],
    );

    let parent = daemon.session_credential(SEED_PROJECT_ID);
    let (status, spawned) = spawn(&daemon, &parent, None);
    let shown = masked(&spawned).to_string().replace(&parent.token, MASK);
    assert_eq!(status, 200, "the spawn answered {shown}");
    let spawned = &spawned["result"];
    assert_eq!(spawned["success"], true, "the spawn answered {shown}");
    let id = |name: &str| spawned[name].as_str().expect("an id").to_owned();
    let (run, child) = (id("run_id"), id("child_session_id"));

    let project = daemon.gobby_home().with_file_name("project");
    // The token admits no other session: the one it names exists and is active in this project.
    let bystander = daemon.query(
        "SELECT status, project_id::text FROM sessions WHERE id = $1::text::uuid",
        &[&BYSTANDER],
    );
    assert_eq!(bystander[0].get::<_, String>(0), "active");
    assert_eq!(bystander[0].get::<_, String>(1), SEED_PROJECT_ID);
    let (status, _) = answer(&project, "foreign");
    assert_eq!(status, 401, "the token was admitted as another session");
    assert_completed(&answer(&project, "own"), OWN);
    assert_eq!(daemon.recorded_calls(), [json!({"payload": OWN})]);

    // Python ran no spawn tool, so the grant the stand-in read came from the native spawn.
    let python_spawns: Vec<Value> = daemon
        .backend_log()
        .into_iter()
        .filter(|record| record["tool_name"] == "spawn_agent")
        .collect();
    assert!(
        python_spawns.is_empty(),
        "Python spawned: {python_spawns:?}"
    );

    let rows = daemon.query(
        "SELECT t.agent_run_id::text, t.title, t.machine_id::text, t.session_id::text
         FROM terminals t WHERE t.agent_run_id = $1::text::uuid",
        &[&run],
    );
    let stored: Vec<[Option<String>; 4]> = rows
        .iter()
        .map(|row| [row.get(0), row.get(1), row.get(2), row.get(3)])
        .collect();
    assert_eq!(
        stored,
        [[
            Some(run),
            Some(AGENT.to_owned()),
            Some(SEED_MACHINE_ID.to_owned()),
            Some(child),
        ]]
    );
    daemon.teardown();
}
