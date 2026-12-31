//! A spawned agent's own token through the full daemon: the native spawn issues it, and the
//! launched CLI presents it itself. Only Codex is a stand-in, a shell script on the daemon's
//! PATH. The token stays between the grant file and the request header: no file, output or
//! assertion holds it.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::session_credential::SessionCredential;
use gobby_daemon::run_terminal::{GtermRunHost, RunHost};
use gobby_test_support::credentials::write_capability_signing_key;
use serde_json::{Value, json};
use uuid::Uuid;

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
/// under another name first, so a reader never sees half of one. The first line marks the start
/// with the script's own path and its working folder.
fn stand_in() -> String {
    format!(
        r#"#!/bin/sh
printf '%s\n' "$0" "$PWD" > started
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

/// The HTTP status and the body of the stand-in's call `name`. `silence` says what is known about
/// the launched CLI when no answer comes.
fn answer(project: &Path, name: &str, silence: impl Fn() -> String) -> (u16, Value) {
    let status = poll_fixture(Instant::now() + LAUNCHED, || {
        fs::read_to_string(project.join(format!("{name}.status"))).ok()
    })
    .unwrap_or_else(|| {
        panic!(
            "the spawned CLI got no answer to its {name} call\n{}",
            silence()
        )
    });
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

/// `text`, unless it could show a credential. A pane wraps a token over two rows, so the check
/// reads the text without its whitespace.
fn checked(text: &str, tokens: &[String]) -> String {
    let joined: String = text.split_whitespace().collect();
    let shows = tokens
        .iter()
        .map(String::as_str)
        .chain(["gobby-agent-v1.", "Bearer"])
        .any(|secret| joined.contains(secret));
    if shows {
        "withheld".to_owned()
    } else {
        text.to_owned()
    }
}

/// Every regular file below `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => found.extend(files(&entry.path())),
            Ok(kind) if kind.is_file() => found.push(entry.path()),
            _ => {}
        }
    }
    found
}

/// What a sandbox refused: the program, the operation and its target of each record.
fn refusals(log: &str) -> Vec<String> {
    let mut found: Vec<String> = log
        .lines()
        .filter_map(|record| {
            let record: Value = serde_json::from_str(record).ok()?;
            let line = record["line"].as_str()?;
            let (program, refused) = line.split_once(" deny(")?;
            let program = program.split_whitespace().last()?.split('(').next()?;
            let (_, refused) = refused.split_once(") ")?;
            Some(format!("{program} {}", refused.lines().next()?))
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The text of the pane `host_terminal_id`, also after its child ended.
fn pane_text(daemon: &GatewayHarness, host_terminal_id: &str) -> Result<String, String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let settings = PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-own-token".into(),
            acquire_timeout: Duration::from_secs(10),
        };
        let pool = Pool::build(daemon.database_url(), settings).map_err(|_| "no pool")?;
        let machine = Uuid::parse_str(SEED_MACHINE_ID).map_err(|error| error.to_string())?;
        let host = GtermRunHost::new(Arc::new(pool), daemon.gobby_home(), machine);
        let mut control = host.open().await.map_err(|error| format!("{error:?}"))?;
        let mut last = String::new();
        // The daemon can be reading the same pane.
        for _ in 0..20 {
            match control
                .snapshot(host_terminal_id, "text", 16_384, 100)
                .await
            {
                Ok(screen) => return Ok(screen.text),
                Err(error) => last = format!("{error:?}"),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(last)
    })
}

/// What tells a launch that failed from a launched CLI that never ran, could not write or still
/// waits. It holds no grant, environment or process arguments.
fn silence(daemon: &GatewayHarness, parent: &SessionCredential) -> String {
    let home = daemon.gobby_home();
    let project = home.with_file_name("project");
    let managed = files(&home.join("runtime/managed-executions"));
    let mut tokens: Vec<String> = managed
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .filter_map(|grant| grant["managed_api_token"].as_str().map(str::to_owned))
        .collect();
    let granted = !tokens.is_empty();
    tokens.push(parent.token.clone());

    let mut names: Vec<String> = fs::read_dir(&project)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let started = fs::read_to_string(project.join("started")).map_or_else(
        |_| "no start marker".to_owned(),
        |text| checked(&text, &tokens),
    );
    let log = fs::read_to_string(home.join("logs/daemon.log")).unwrap_or_default();
    let preparation: Vec<String> = log
        .lines()
        .filter(|line| line.contains("Agent launch preparation failed"))
        .map(|line| checked(line, &tokens))
        .collect();
    let exits: Vec<String> = log
        .lines()
        .filter(|line| line.contains("Terminal exited"))
        .filter_map(|line| line.split("exit_code=").nth(1)?.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    let refused: Vec<String> = managed
        .iter()
        .filter(|path| path.ends_with("logs/violations.jsonl"))
        .filter_map(|path| fs::read_to_string(path).ok())
        .flat_map(|log| refusals(&log))
        .collect();
    let refused = checked(&format!("{refused:?}"), &tokens);

    let rows = daemon.query(
        "SELECT r.status::text, r.error, t.state::text, t.locator ->> 'host_terminal_id'
         FROM agent_runs r LEFT JOIN terminals t ON t.agent_run_id = r.id
         WHERE r.parent_session_id = $1::text::uuid",
        &[&parent.session_id],
    );
    let state: Vec<[Option<String>; 3]> = rows
        .iter()
        .map(|row| {
            let error: Option<String> = row.get(1);
            let error = error.map(|error| checked(&error, &tokens));
            [row.get(0), error, row.get(2)]
        })
        .collect();
    let host_terminal: Option<String> = rows.first().and_then(|row| row.get(3));
    let pane = match host_terminal {
        _ if !granted => "withheld: no grant was read".to_owned(),
        None => "the run has no host pane".to_owned(),
        Some(id) => match pane_text(daemon, &id) {
            Ok(text) => checked(&text, &tokens),
            Err(error) => format!("unreadable: {}", checked(&error, &tokens)),
        },
    };
    format!(
        "run status, run error, terminal state: {state:?}\nfailed preparation: \
         {preparation:?}\nterminal exit codes: {exits:?}\nproject files: {names:?}\nstand-in path and folder: {started}\n\
         sandbox refusals: {refused}\npane:\n{pane}"
    )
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
    assert_eq!(refused["success"], false, "it answered {shown}");
    assert_eq!(refused["error_code"], "node_offline", "it answered {shown}");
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
    let silence = || silence(&daemon, &parent);
    assert_eq!(status, 200, "the spawn answered {shown}");
    let launched = spawned["success"] == true && spawned["result"]["success"] != false;
    assert!(launched, "the spawn answered {shown}\n{}", silence());
    let spawned = &spawned["result"];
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
    let (status, _) = answer(&project, "foreign", silence);
    assert_eq!(status, 401, "the token was admitted as another session");
    assert_completed(&answer(&project, "own", silence), OWN);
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
