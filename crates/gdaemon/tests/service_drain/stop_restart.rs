//! `gobby stop` and `gobby restart` against a Rust-mode worker. The CLI takes the admin routes,
//! which Python serves: the stop runs Python's own shutdown sequence in the worker, any frame that
//! reached the stopping worker is answered `worker_unusable` and runs nothing, and a restart
//! reaches a new open generation.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gobby_core::api_key_format;
use gobby_core::capability_signing_key::{
    capability_signing_key_path, read_capability_signing_key,
};
use gobby_core::local_token::AGENT_API_TOKEN_ENV;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token};
use gobby_test_support::full_daemon::{SeedContext, pid_alive};
use gobby_test_support::http_sender::post_json;
use serde_json::{Value, json};

use super::{
    Drain, assert_clean, case, gobby_cli, http_stop_frame_failures, start, start_seeded, test_hub,
    wait_until,
};

const EXECUTE: &str = "/api/hooks/execute";
const STOP_COUNT: &str = "fixture_drain_stop_count";
const TOOL_COUNT: &str = "fixture_drain_tool_count";
const PERMISSION_COUNT: &str = "fixture_drain_permission_count";
const STOP_REASON: &str = "fixture holds the draining Stop";
const TOOL_REASON: &str = "fixture holds the draining Read";
const PERMISSION_REASON: &str = "fixture holds the draining permission request";

/// The two sessions a message goes between, both live.
fn pair() -> Value {
    json!([
        {
            "label": "listener",
            "status": "active",
            "session_type": "terminal",
            "source": "claude",
            "age_minutes": 0,
            "run": null,
        },
        {
            "label": "peer",
            "status": "active",
            "session_type": "terminal",
            "source": "claude",
            "age_minutes": 0,
            "run": null,
        },
    ])
}

/// A Stop hook for the listener session, as a CLI's hook sends it.
fn stop_hook(drain: &Drain) -> (u16, Value) {
    hook(drain, "stop", "Stop")
}

fn hook(drain: &Drain, hook_type: &str, name: &str) -> (u16, Value) {
    let body = json!({
        "schema_version": 1,
        "hook_type": hook_type,
        "source": "claude",
        "critical": false,
        "response_capability": "hook-response.v1",
        "input_data": {
            "session_id": drain.external_ids["listener"],
            "hook_event_name": name,
            "machine_id": drain.machine_id,
            "terminal_context": {"gobby_session_id": drain.session_ids["listener"]},
            "stop_hook_active": false,
            "tool_name": "Read",
            "tool_input": {"file_path": "fixture.txt"},
        },
    });
    let url = format!("{}{EXECUTE}", drain.daemon.front_door());
    post_json(&url, Some(drain.daemon.operator_key()), &body)
        .unwrap_or_else(|error| (0, json!({"transport": error.to_string()})))
}

fn shutdown_refusal() -> (u16, Value) {
    (
        503,
        json!({"error": "Daemon is shutting down", "code": "shutdown_in_progress"}),
    )
}

fn seed_hook_rules(context: &SeedContext<'_>, seeded: &Value) -> Result<(), String> {
    let project = gobby_core::project::read_project_id(context.project_dir)
        .map_err(|_| "the rule fixture has no project")?;
    let listener = seeded["session_ids"]["listener"]
        .as_str()
        .ok_or("the rule fixture has no listener")?;
    let mut db = connect_readwrite_without_grant(context.database_url)
        .map_err(|_| "connect to the isolated hook-rule fixture database")?;
    let counters = json!({STOP_COUNT: 0, TOOL_COUNT: 0, PERMISSION_COUNT: 0});
    db.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)
         ON CONFLICT (session_id) DO UPDATE
         SET variables = session_variables.variables || EXCLUDED.variables",
        &[&listener, &counters],
    )
    .map_err(|_| "initialize the isolated listener's hook counters")?;

    for (event, counter, reason) in [
        ("stop", STOP_COUNT, STOP_REASON),
        ("before_tool", TOOL_COUNT, TOOL_REASON),
        ("permission_request", PERMISSION_COUNT, PERMISSION_REASON),
    ] {
        // The first evaluation advances 0 to 1. A further evaluation advances 1 to 2.
        // A session without an initialized counter matches neither rule.
        for (count, priority) in [(1, 10_i32), (0, 20_i32)] {
            let name = format!("{counter}-{count}");
            let mut block = json!({"type": "block", "reason": reason});
            if event == "before_tool" {
                block["tools"] = json!(["Read"]);
            }
            let body = json!({
                "event": event,
                "when": format!("variables.get('{counter}', -1) == {count}"),
                "effects": [
                    {"type": "set_variable", "variable": counter, "value": count + 1},
                    block,
                ],
            });
            db.execute(
                "INSERT INTO rule_definitions
                     (id, name, priority, definition_json, enabled, tags, project_id, source)
                 VALUES (gen_random_uuid(), $1, $2, $3, true, '[\"default\"]'::jsonb,
                     $4::text::uuid, 'project')",
                &[&name, &priority, &body, &project],
            )
            .map_err(|_| format!("seed the isolated rule {name}"))?;
        }
    }
    Ok(())
}

fn fixture_count(drain: &Drain, counter: &str) -> Option<i64> {
    let listener = drain.session_ids["listener"].as_str()?;
    let row = connect_readwrite_without_grant(&drain.database_url)
        .ok()?
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&listener],
        )
        .ok()??;
    let variables: Value = row.try_get(0).ok()?;
    variables[counter].as_i64()
}

fn receipt_count(drain: &Drain) -> Option<i64> {
    connect_readwrite_without_grant(&drain.database_url)
        .ok()?
        .query_one("SELECT count(*) FROM hook_receipt_effects", &[])
        .ok()?
        .try_get(0)
        .ok()
}

fn check_hook_verdict(
    (status, body): &(u16, Value),
    event: &str,
    reason: &str,
    failures: &mut Vec<String>,
) {
    let (decision, actual_reason) = match event {
        "Stop" => (&body["decision"], &body["reason"]),
        _ => (
            &body["hookSpecificOutput"]["permissionDecision"],
            &body["hookSpecificOutput"]["permissionDecisionReason"],
        ),
    };
    let action = if event == "Stop" { "block" } else { "deny" };
    if *status != 200
        || decision != action
        || !actual_reason
            .as_str()
            .is_some_and(|value| value.contains(reason))
    {
        failures.push(format!(
            "the {event} decision names the fixture rule: {status} {body}"
        ));
    }
}

/// One message from the listener to the peer through the agents tool route: a write whose
/// dispatch leaves a row.
fn send_message(drain: &Drain) -> (u16, Value) {
    let body = json!({
        "target": "session",
        "target_id": drain.session_ids["peer"],
        "from_session": drain.session_ids["listener"],
        "content": "drain probe",
        "wake": false,
    });
    let url = format!(
        "{}/api/mcp/gobby-agents/tools/send_message",
        drain.daemon.front_door()
    );
    post_json(&url, Some(drain.daemon.operator_key()), &body)
        .unwrap_or_else(|error| (0, json!({"transport": error.to_string()})))
}

/// The messages of `message_type` the seed snapshot counts for `label`.
fn inbox_count(snapshot: &Value, label: &str, kind: &str) -> Option<u64> {
    snapshot["tables"]["session_inbox"]
        .as_array()?
        .iter()
        .find(|row| row["label"] == json!(label))?[kind]
        .as_u64()
}

/// Runs `gobby <command>` on its own thread; the stop waits for gdaemon's exit, which the parked
/// worker holds back.
fn cli_thread(drain: &Drain, command: &'static str) -> thread::JoinHandle<Result<String, String>> {
    let home = drain.home.clone();
    let bin_dir = drain.bin.dir.clone();
    thread::spawn(move || {
        let output = gobby_cli(&home, &bin_dir, &[command])?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.status.success() {
            Ok(text)
        } else {
            Err(format!(
                "gobby {command} exited with {}:\n{text}",
                output.status
            ))
        }
    })
}

fn join(handle: thread::JoinHandle<Result<String, String>>) -> Result<String, String> {
    handle
        .join()
        .unwrap_or_else(|_| Err("the CLI thread panicked".to_owned()))
}

/// `gobby stop` runs Python's shutdown in the worker from the admin route: gdaemon sends no
/// signal and no frame, a Stop hook sent during the Stop-hook grace is forwarded and served, and
/// a write sent then is dispatched once. gdaemon exits with the worker and replaces nothing.
#[test]
fn gobby_stop_serves_the_stop_hook_grace_and_sends_the_stopping_worker_no_frame() {
    let Some(_url) = test_hub() else { return };
    let drain = case(
        "drain-stop-grace",
        pair(),
        &["sessions", "session_inbox"],
        json!({
            "park": {"step": "stop_hook_grace", "mode": "yield", "release": true},
            "requests": EXECUTE,
        }),
    );
    let mut drain = start_seeded(&drain, seed_hook_rules).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let worker = drain.daemon.current_worker_pid().expect("a worker");
    // When each stop phase was reached, from the CLI's start; reported with the CLI's own text
    // when anything fails, since the CLI names why it left the admin route for a signal.
    let began = Instant::now();
    let mut phases: Vec<(&str, Duration)> = Vec::new();
    let stop = cli_thread(&drain, "stop");
    if let Err(failure) = drain.wait_parked("the Stop-hook grace") {
        failures.push(failure);
    } else {
        phases.push(("parked in the grace", began.elapsed()));
        let admission = drain.admission();
        if admission.as_deref() != Some("open") {
            failures.push(format!(
                "admission stays open through the Stop-hook grace: {admission:?}"
            ));
        }
        let before = fixture_count(&drain, STOP_COUNT);
        let decision = stop_hook(&drain);
        phases.push(("stop hook answered", began.elapsed()));
        let posts = drain.worker_posts(worker, EXECUTE);
        if posts != 0 {
            failures.push(format!(
                "Stop in the open grace: worker POSTs {posts}, expected 0"
            ));
        }
        check_hook_verdict(&decision, "Stop", STOP_REASON, &mut failures);
        let after = fixture_count(&drain, STOP_COUNT);
        if (before, after) != (Some(0), Some(1)) {
            failures.push(format!(
                "the Stop rule runs once during grace: {before:?} to {after:?}"
            ));
        }
        let (status, body) = send_message(&drain);
        phases.push(("write answered", began.elapsed()));
        if status != 200 {
            failures.push(format!(
                "a write in the grace is forwarded and served: {status} {body}"
            ));
        }
        if let Err(failure) = drain.release() {
            failures.push(failure);
        }
        phases.push(("released", began.elapsed()));
    }
    // Admission is read until gdaemon exits; once the worker has exited, the exit's reset leaves
    // it unbound.
    let sampled = drain.sample_until_exit(worker);
    phases.push(("gdaemon exited", began.elapsed()));
    match sampled {
        Ok(samples) => {
            let after: Vec<_> = samples
                .iter()
                .filter(|sample| !sample.worker_alive && sample.state.is_some())
                .filter(|sample| sample.state.as_deref() != Some("unbound"))
                .collect();
            if !after.is_empty() {
                failures.push(format!(
                    "the worker's exit resets admission to unbound: {after:?}"
                ));
            }
        }
        Err(failure) => failures.push(failure),
    }
    let cli = join(stop).unwrap_or_else(|failure| {
        failures.push("`gobby stop` failed; its text is below".to_owned());
        failure
    });
    phases.push(("gobby stop returned", began.elapsed()));
    let events = drain.events_of(worker);
    if events != ["signal", "shutdown", "exit"] {
        failures.push(format!(
            "the route stopped the worker: gdaemon's SIGTERM (W2, worker_terminated), one \
             shutdown, a clean exit: {events:?}"
        ));
    }
    failures.extend(http_stop_frame_failures(&drain.frames()));
    if drain.boots() != 1 {
        failures.push(format!(
            "the stop replaces no worker: {} boots",
            drain.boots()
        ));
    }
    match drain.snapshot() {
        Ok(snapshot) => {
            for (label, kind, wanted) in [
                ("peer", "message", 1),
                ("listener", "daemon_hold", 0),
                ("peer", "daemon_hold", 0),
            ] {
                let observed = inbox_count(&snapshot, label, kind);
                if observed != Some(wanted) {
                    failures.push(format!(
                        "{label} holds {wanted} {kind} row(s): {observed:?} in {snapshot}"
                    ));
                }
            }
        }
        Err(failure) => failures.push(failure),
    }
    let home = drain.home.clone();
    failures.extend(drain.teardown());
    if !failures.is_empty() {
        failures.push(format!(
            "stop phases after `gobby stop` began: {phases:?}; home {}; `gobby stop` said:\n{cli}",
            home.display()
        ));
    }
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// After Python's admission close a request reaches the worker and is refused there, and the
/// write it carried leaves no row.
#[test]
fn gobby_stop_dispatches_nothing_after_the_admission_close() {
    let Some(_url) = test_hub() else { return };
    let drain = case(
        "drain-stop-admission-closed",
        pair(),
        &["sessions", "session_inbox"],
        json!({
            "park": {"step": "admission_closed", "mode": "yield", "release": true},
            "park_replacement": true,
            "requests": EXECUTE,
            "path": super::node_dir().map(|dir| dir.display().to_string()),
        }),
    );
    let drain = start_seeded(&drain, seed_hook_rules).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let (worker, generation) = drain.arm_replacement().expect("arm replacement after Open");
    let restart = cli_thread(&drain, "restart");
    if let Err(failure) = drain.wait_parked("the admission close") {
        failures.push(failure);
    } else {
        let (status, body) = send_message(&drain);
        if status != 503 || body["code"] != json!("shutdown_in_progress") {
            failures.push(format!(
                "a write after Python admission closes gets the worker's shutdown refusal: \
                 {status} {body}"
            ));
        }
        if let Err(failure) = drain.release() {
            failures.push(failure);
        }
    }
    match drain.wait_replacement(worker, generation) {
        Ok(replacement) => {
            let receipts_before = receipt_count(&drain);
            let response = stop_hook(&drain);
            if response != shutdown_refusal() {
                failures.push(format!(
                    "Stop in the closed generation gap: {response:?}, expected {:?}",
                    shutdown_refusal()
                ));
            }
            let posts = (
                drain.worker_posts(worker, EXECUTE),
                drain.worker_posts(replacement, EXECUTE),
            );
            let effect = fixture_count(&drain, STOP_COUNT);
            if posts != (0, 0) || effect != Some(0) || !drain.stop_hooks().is_empty() {
                failures.push(format!("a refused Stop reaches neither worker nor rule: posts {posts:?}, count {effect:?}"));
            }
            let receipts_after = receipt_count(&drain);
            if receipts_after.is_none() || receipts_after != receipts_before {
                failures.push(format!(
                    "a refused Stop leaves receipts unchanged: {receipts_before:?} to {receipts_after:?}"
                ));
            }
        }
        Err(failure) => failures.push(failure),
    }
    if let Err(failure) = drain.release_replacement() {
        failures.push(failure);
    }
    if let Err(failure) = join(restart) {
        failures.push(failure);
    }
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
    } else {
        check_hook_verdict(&stop_hook(&drain), "Stop", STOP_REASON, &mut failures);
        if fixture_count(&drain, STOP_COUNT) != Some(1) {
            failures.push("the replacement's open generation runs the Stop rule once".to_owned());
        }
    }
    match drain.snapshot() {
        Ok(snapshot) => {
            let observed = inbox_count(&snapshot, "peer", "message");
            if observed != Some(0) {
                failures.push(format!(
                    "a write after the admission close leaves no row: {observed:?} in {snapshot}"
                ));
            }
        }
        Err(failure) => failures.push(failure),
    }
    failures.extend(drain.teardown());
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn committed_stop_answers_stop_and_pre_tool_use_natively() {
    let Some(_url) = test_hub() else { return };
    let spec = case(
        "drain-committed-stop-native",
        pair(),
        &["sessions"],
        json!({
            "park": {"step": "stop_hook_grace", "mode": "yield", "release": true},
            "requests": EXECUTE,
        }),
    );
    let mut drain = start_seeded(&spec, seed_hook_rules).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let worker = drain.daemon.current_worker_pid().expect("a worker");
    let stop = cli_thread(&drain, "stop");
    match drain.wait_parked("the committed Stop-hook grace") {
        Ok(()) => {
            if drain.admission().as_deref() != Some("open") {
                failures.push("admission stays Open for both committed-stop decisions".to_owned());
            }
            let stop_before = fixture_count(&drain, STOP_COUNT);
            let stop_reply = stop_hook(&drain);
            let stop_after = fixture_count(&drain, STOP_COUNT);
            let tool_before = fixture_count(&drain, TOOL_COUNT);
            let tool_reply = hook(&drain, "pre-tool-use", "PreToolUse");
            let tool_after = fixture_count(&drain, TOOL_COUNT);
            let posts = drain.worker_posts(worker, EXECUTE);
            if posts != 0 {
                failures.push(format!(
                    "Stop and PreToolUse in the committed stop: worker POSTs {posts}, expected 0"
                ));
            }
            check_hook_verdict(&stop_reply, "Stop", STOP_REASON, &mut failures);
            check_hook_verdict(&tool_reply, "PreToolUse", TOOL_REASON, &mut failures);
            for (event, before, after) in [
                ("Stop", stop_before, stop_after),
                ("PreToolUse", tool_before, tool_after),
            ] {
                if (before, after) != (Some(0), Some(1)) {
                    failures.push(format!(
                        "the {event} rule runs once: {before:?} to {after:?}"
                    ));
                }
            }
            if let Err(failure) = drain.release() {
                failures.push(failure);
            }
        }
        Err(failure) => failures.push(failure),
    }
    if let Err(failure) = drain.wait_daemon_exit() {
        failures.push(failure);
    }
    if let Err(failure) = join(stop) {
        failures.push(failure);
    }
    failures.extend(drain.teardown());
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

struct SpawnedHook<'a> {
    session_id: &'a str,
    run_id: String,
    token: String,
}

fn spawned_hook<'a>(drain: &'a Drain, project_id: &str) -> Result<SpawnedHook<'a>, String> {
    let session_id = drain.session_ids["listener"]
        .as_str()
        .ok_or("missing fixture listener session")?;
    let machine_id = drain.machine_id.as_str().ok_or("missing fixture machine")?;
    let mut database = gobby_core::postgres::connect_readwrite_without_grant(&drain.database_url)
        .map_err(|_| "connect to the isolated drain database")?;
    let run_id: String = database
        .query_opt(
            "SELECT run.id::text
             FROM sessions AS seat
             JOIN agent_runs AS run
               ON run.id = seat.agent_run_id AND run.child_session_id = seat.id
             WHERE seat.id = $1::text::uuid AND seat.project_id = $2::text::uuid
               AND seat.machine_id = $3::text::uuid AND run.machine_id = seat.machine_id
               AND run.status IN ('queued', 'pending', 'running')",
            &[&session_id, &project_id, &machine_id],
        )
        .map_err(|_| "read the isolated listener run")?
        .ok_or("fixture listener has no active, mutually bound run")?
        .get(0);

    let root = drain
        .daemon
        .run_root()
        .canonicalize()
        .map_err(|_| "resolve the isolated daemon fixture root")?;
    let home = drain
        .home
        .canonicalize()
        .map_err(|_| "resolve the isolated daemon fixture home")?;
    let key_path = capability_signing_key_path(&home);
    if home == root || !home.starts_with(&root) || !key_path.starts_with(&home) {
        return Err("the capability signing key must be inside the isolated daemon fixture".into());
    }
    if !key_path.is_file() {
        return Err("the isolated daemon fixture signing key is missing".into());
    }
    let key = read_capability_signing_key(&home)
        .map_err(|_| "read the isolated daemon fixture signing key")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "fixture clock precedes the Unix epoch")?
        .as_secs() as i64;
    let token = mint_agent_token(
        key.as_bytes(),
        &AgentTokenClaims {
            session_id,
            project_id,
            machine_id,
            iat: now,
            exp: now + 300,
            agent_run_id: Some(&run_id),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    Ok(SpawnedHook {
        session_id,
        run_id,
        token,
    })
}

fn ghook_command(drain: &Drain, root: &Path) -> Command {
    let binary = Path::new(super::GDAEMON).with_file_name("ghook");
    assert!(
        binary.is_absolute() && binary.is_file(),
        "service_drain requires the candidate target's ghook binary at {}",
        binary.display()
    );
    let mut command = Command::new(binary);
    command
        .env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("GOBBY_HOME", root.join("state"))
        .env("TMPDIR", root)
        .env("GOBBY_DAEMON_URL", drain.daemon.front_door())
        .env_remove(AGENT_API_TOKEN_ENV)
        .env_remove("GOBBY_AGENT_RUN_ID")
        .env_remove("GOBBY_SESSION_ID")
        .env_remove("GOBBY_IS_SPAWNED_AGENT");
    command
}

fn prepare_unspawned_hook(drain: &Drain, root: &Path, inbox: &Path) -> Result<(), String> {
    let fixture_key = serde_json::to_string(drain.daemon.operator_key())
        .map_err(|_| "serialize fixture machine key")?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("state/bootstrap.yaml"))
        .map_err(|_| "create isolated bootstrap")?;
    writeln!(file, "api_key: {fixture_key}").map_err(|_| "write isolated bootstrap")?;
    let mode = file
        .metadata()
        .map_err(|_| "read isolated bootstrap permissions")?
        .permissions()
        .mode();
    if mode & 0o777 != 0o600 {
        return Err("the isolated bootstrap must have mode 0600".into());
    }
    drop(file);

    let output = ghook_command(drain, root)
        .args(["--diagnose", "--cli", "codex", "--type", "PreToolUse"])
        .output()
        .map_err(|_| "start isolated ghook diagnose")?;
    if !output.status.success() {
        return Err("isolated ghook diagnose failed".into());
    }
    let diagnosis: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| "parse isolated ghook diagnose")?;
    if diagnosis["api_key_present"] != json!(true)
        || diagnosis["daemon_url"] != json!(drain.daemon.front_door())
        || diagnosis["failure_dir"] != json!(inbox.join("failures"))
    {
        return Err("ghook diagnose must identify the isolated bootstrap, daemon and inbox".into());
    }
    Ok(())
}

fn run_ghook(
    drain: &Drain,
    root: &Path,
    hook_type: &str,
    spawned: Option<&SpawnedHook<'_>>,
    enqueue_only: bool,
) -> Result<Output, String> {
    let mut command = ghook_command(drain, root);
    command
        .args(["--gobby-owned", "--cli", "codex", "--type", hook_type])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(spawned) = spawned {
        command
            .env("GOBBY_IS_SPAWNED_AGENT", "1")
            .env("GOBBY_SESSION_ID", spawned.session_id)
            .env("GOBBY_AGENT_RUN_ID", &spawned.run_id)
            .env(AGENT_API_TOKEN_ENV, &spawned.token);
    }
    if enqueue_only {
        command.arg("--enqueue-only");
    }
    let input = json!({
        "session_id": drain.external_ids["listener"],
        "cwd": root,
        "hook_event_name": hook_type,
        "tool_name": "Read",
        "tool_input": {"file_path": root.join("example.txt")},
    });
    let mut child = command
        .spawn()
        .map_err(|error| format!("start ghook: {error}"))?;
    let input_result = child
        .stdin
        .take()
        .expect("piped hook input")
        .write_all(input.to_string().as_bytes());
    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait for ghook: {error}"))?;
    input_result.map_err(|error| format!("write the fixture hook: {error}"))?;
    Ok(output)
}

fn fixture_inbox_json(path: &Path) -> Result<Vec<Value>, String> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path).map_err(|error| format!("read fixture inbox: {error}"))? {
        let path = entry
            .map_err(|error| format!("read fixture inbox entry: {error}"))?
            .path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let raw =
                std::fs::read(&path).map_err(|error| format!("read fixture JSON: {error}"))?;
            entries.push(
                serde_json::from_slice(&raw)
                    .map_err(|error| format!("parse fixture JSON: {error}"))?,
            );
        }
    }
    Ok(entries)
}

fn check_held_tool_decisions(
    drain: &Drain,
    project_id: &str,
    spawned_hook: &SpawnedHook<'_>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    for hook in [None, Some(spawned_hook)] {
        let spawned = hook.is_some();
        let root = tempfile::tempdir_in(drain.daemon.run_root())
            .map_err(|error| format!("create ghook fixture root: {error}"))?;
        let project = root.path().join(".gobby");
        std::fs::create_dir(&project)
            .and_then(|()| {
                std::fs::write(
                    project.join("project.json"),
                    json!({"id": project_id}).to_string(),
                )
            })
            .map_err(|error| format!("write isolated ghook project metadata: {error}"))?;
        let inbox = root.path().join("state/hooks/inbox");
        std::fs::create_dir_all(&inbox)
            .map_err(|error| format!("create isolated inbox: {error}"))?;
        if !spawned {
            prepare_unspawned_hook(drain, root.path(), &inbox)?;
        }
        for hook_type in ["PreToolUse", "PermissionRequest"] {
            if let Err(failure) =
                check_held_tool_decision(drain, root.path(), &inbox, hook_type, hook)
            {
                failures.push(failure);
            }
        }
        match run_ghook(drain, root.path(), "SessionEnd", hook, true).and_then(|output| {
            if !output.status.success() {
                return Err(format!(
                    "the SessionEnd enqueue-only control exited with {} (spawned={spawned})",
                    output.status
                ));
            }
            fixture_inbox_json(&inbox)
        }) {
            Ok(envelopes) if envelopes.len() == 1 && envelopes[0]["hook_type"] == "SessionEnd" => {}
            Ok(_) => failures.push(format!(
                "only the enqueue-only control spools under the fixture root with spawned={spawned}"
            )),
            Err(failure) => failures.push(failure),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

fn check_unauthenticated_gap(drain: &Drain, key: Option<&str>, failures: &mut Vec<String>) {
    let credential = if key.is_some() {
        "unknown key"
    } else {
        "no key"
    };
    let effect_counts = || {
        (
            receipt_count(drain),
            fixture_count(drain, TOOL_COUNT),
            fixture_count(drain, PERMISSION_COUNT),
        )
    };
    let before = effect_counts();
    let url = format!("{}{EXECUTE}", drain.daemon.front_door());
    match post_json(&url, key, &json!({})) {
        Ok(response) if response == shutdown_refusal() => {}
        Ok((status, body)) => failures.push(format!(
            "gap execute with {credential}: status={status}, status_unavailable={}, backend_present={}, exact_shutdown_body=false",
            body["status"] == "unavailable",
            body.get("backend").is_some()
        )),
        Err(error) => failures.push(format!("send gap execute with {credential}: {error}")),
    }
    let after = effect_counts();
    if before != (Some(0), Some(0), Some(0)) || after != before {
        failures.push(format!(
            "gap execute with {credential} keeps receipt and rule counts at zero: {before:?} to {after:?}"
        ));
    }
}

fn check_held_tool_decision(
    drain: &Drain,
    root: &Path,
    inbox: &Path,
    hook_type: &str,
    hook: Option<&SpawnedHook<'_>>,
) -> Result<(), String> {
    let spawned = hook.is_some();
    let artifacts = inbox.join("failures");
    let before = if artifacts
        .try_exists()
        .map_err(|error| format!("inspect fixture failure artifacts: {error}"))?
    {
        fixture_inbox_json(&artifacts)?
    } else {
        Vec::new()
    };
    let output = run_ghook(drain, root, hook_type, hook, false)?;
    let after = fixture_inbox_json(&artifacts)?;
    let new: Vec<_> = after
        .iter()
        .filter(|failure| !before.contains(failure))
        .collect();
    let [failure] = new.as_slice() else {
        return Err(format!(
            "expected one new {hook_type} failure artifact with spawned={spawned}"
        ));
    };
    let (_, expected) = shutdown_refusal();
    let preview = failure["response_body_preview"]
        .as_str()
        .unwrap_or_default();
    if failure["status_code"] != json!(503)
        || failure["failure_kind"] != json!("http")
        || serde_json::from_str::<Value>(preview).ok().as_ref() != Some(&expected)
    {
        let status = failure["status_code"].as_u64().unwrap_or(0);
        let kind = failure["failure_kind"]
            .as_str()
            .filter(|kind| matches!(*kind, "http" | "timeout" | "connect" | "transport"))
            .unwrap_or("other");
        let preview = serde_json::from_str::<Value>(preview).unwrap_or(Value::Null);
        let error_equal = preview["error"] == expected["error"];
        let code_equal = preview["code"] == expected["code"];
        let code = preview["code"]
            .as_str()
            .filter(|code| {
                (1..=40).contains(&code.len())
                    && code
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            })
            .unwrap_or("other");
        return Err(format!(
            "{hook_type} ghook must observe the exact HTTP shutdown refusal with spawned={spawned}: \
                 status_code={status}, failure_kind={kind}, error_equal={error_equal}, \
                 code_equal={code_equal}, code={code}"
        ));
    }
    if !output.status.success() {
        return Err(format!(
            "ghook {hook_type} exited with {} for the shutdown refusal (spawned={spawned})",
            output.status
        ));
    }
    if hook_type == "PreToolUse" || !output.stdout.iter().all(u8::is_ascii_whitespace) {
        let verdict: Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("parse ghook verdict: {error}"))?;
        let decision = match hook_type {
            "PreToolUse" => &verdict["hookSpecificOutput"]["permissionDecision"],
            _ => &verdict["hookSpecificOutput"]["decision"]["behavior"],
        };
        if decision != "deny" {
            return Err(format!(
                "the host denies {hook_type} with spawned={spawned}"
            ));
        }
    }
    if !fixture_inbox_json(inbox)?.is_empty() {
        return Err(format!(
            "a refused {hook_type} produces no spool entry with spawned={spawned}"
        ));
    }
    Ok(())
}

#[test]
fn native_stop_refuses_live_tool_decisions_on_spawned_and_unspawned_seats() {
    let Some(_url) = test_hub() else { return };
    let mut sessions = pair();
    sessions[0]["run"] = json!("hook-seat");
    let mut spec = case(
        "drain-stop-live-tool-decisions",
        sessions,
        &["sessions"],
        json!({
            "park_replacement": true,
            "path": super::node_dir().map(|dir| dir.display().to_string()),
            "requests": EXECUTE,
        }),
    );
    spec["seed"]["runs"] = json!([{
        "label": "hook-seat",
        "agent_name": "fixture-hook-seat",
        "status": "queued",
        "resume_metadata": {},
        "terminal": null,
        "age_minutes": 0,
    }]);
    let drain = start_seeded(&spec, seed_hook_rules).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let project_id = gobby_core::project::read_project_id(&drain.daemon.run_root().join("project"))
        .expect("read the isolated daemon fixture project");
    let spawned = match spawned_hook(&drain, &project_id) {
        Ok(spawned) => spawned,
        Err(failure) => {
            failures.push(failure);
            failures.extend(drain.teardown());
            return assert_clean(&failures);
        }
    };
    let (worker, generation) = drain.arm_replacement().expect("arm replacement after Open");
    let unknown_key = api_key_format::encode(&[0x53; 32]);
    let restart = cli_thread(&drain, "restart");
    match drain.wait_replacement(worker, generation) {
        Ok(replacement) => {
            let counters = [TOOL_COUNT, PERMISSION_COUNT];
            let before = counters.map(|counter| fixture_count(&drain, counter));
            let receipts_before = receipt_count(&drain);
            if let Err(failure) = check_held_tool_decisions(&drain, &project_id, &spawned) {
                failures.push(failure);
            }
            check_unauthenticated_gap(&drain, None, &mut failures);
            check_unauthenticated_gap(&drain, Some(&unknown_key), &mut failures);
            let after = counters.map(|counter| fixture_count(&drain, counter));
            if before != [Some(0), Some(0)] || after != before {
                failures.push(format!(
                    "refused live decisions leave both rule counters at zero: {before:?} to {after:?}"
                ));
            }
            let receipts_after = receipt_count(&drain);
            if receipts_after.is_none() || receipts_after != receipts_before {
                failures.push(format!(
                    "refused live decisions leave receipts unchanged: {receipts_before:?} to {receipts_after:?}"
                ));
            }
            let posts = (
                drain.worker_posts(worker, EXECUTE),
                drain.worker_posts(replacement, EXECUTE),
            );
            if posts != (0, 0) {
                failures.push(format!(
                    "no gap execute reaches a worker: worker POSTs {posts:?}"
                ));
            }
        }
        Err(failure) => failures.push(failure),
    }
    if let Err(failure) = drain.release_replacement() {
        failures.push(failure);
    }
    if let Err(failure) = join(restart) {
        failures.push(failure);
    }
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
    } else {
        let replacement = drain
            .daemon
            .current_worker_pid()
            .expect("the open replacement");
        let before = drain.worker_posts(replacement, EXECUTE);
        let url = format!("{}{EXECUTE}", drain.daemon.front_door());
        let status = post_json(&url, None, &json!({})).map(|(status, _)| status);
        if !matches!(status, Ok(401)) {
            failures.push(format!(
                "the first post-open unauthenticated execute returns 401: {status:?}"
            ));
        }
        let after = drain.worker_posts(replacement, EXECUTE);
        if after != before {
            failures.push(format!(
                "the first post-open unauthenticated execute never forwards: worker POSTs {before} to {after}"
            ));
        }
    }
    for name in ["daemon.log", "daemon_stdout.log", "daemon_error.log"] {
        match std::fs::read_to_string(drain.home.join("logs").join(name)) {
            Ok(log) if !log.contains(&unknown_key) && !log.contains("Authorization") => {}
            Ok(_) => failures.push(format!(
                "{name} records a credential or Authorization header"
            )),
            Err(error) => failures.push(format!(
                "read the captured {name} for credential check: {error}"
            )),
        }
    }
    failures.extend(drain.teardown());
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// `gobby restart` retires the worker through Python's shutdown with the restart intent, which
/// sends the hold notice once; gdaemon replaces the worker and the new generation opens.
#[test]
fn gobby_restart_sends_the_hold_notice_and_reaches_a_new_open() {
    let Some(_url) = test_hub() else { return };
    // The worker's restart proof runs the sandbox preflight, which needs the host's Node.js.
    let node = super::node_dir().map(|dir| dir.display().to_string());
    let drain = case(
        "drain-restart",
        pair(),
        &["sessions", "session_inbox"],
        json!({"path": node}),
    );
    let drain = start(&drain).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let worker = drain.daemon.current_worker_pid().expect("a worker");
    let generation = drain.generation();
    let restart = cli_thread(&drain, "restart");
    // Admission is read from the restart until the new generation opens: the retired worker's
    // exit resets it, so a read after that exit and before the new open finds it unbound.
    let mut reset_seen = false;
    let replaced = wait_until(super::OPEN_WAIT, || {
        let state = drain.admission();
        if !pid_alive(worker) && state.as_deref() == Some("unbound") {
            reset_seen = true;
        }
        drain.boots() == 2 && state.as_deref() == Some("open")
    });
    if !replaced {
        failures.push(format!(
            "the restart replaced the worker once and the new one opened: {} boots, admission \
             {:?}",
            drain.boots(),
            drain.admission()
        ));
    }
    if !reset_seen {
        failures.push(
            "admission was read unbound after the retired worker exited and before the new \
             generation opened"
                .to_owned(),
        );
    }
    if let Err(failure) = join(restart) {
        failures.push(failure);
    }
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
    }
    let reopened = drain.generation();
    match (generation, reopened) {
        (Some(before), Some(after)) if after > before => {}
        _ => failures.push(format!(
            "the new worker opened a later generation: {generation:?} then {reopened:?}"
        )),
    }
    let events = drain.events_of(worker);
    if events != ["signal", "shutdown", "exit"] {
        failures.push(format!(
            "the route retired the worker: gdaemon's SIGTERM (W2, worker_terminated), one \
             shutdown, a clean exit: {events:?}"
        ));
    }
    let retired: Vec<Value> = drain
        .frames()
        .into_iter()
        .filter(|frame| frame["pid"] == json!(worker))
        .collect();
    failures.extend(http_stop_frame_failures(&retired));
    match drain.snapshot() {
        Ok(snapshot) => {
            for label in ["listener", "peer"] {
                let observed = inbox_count(&snapshot, label, "daemon_hold");
                if observed != Some(1) {
                    failures.push(format!(
                        "{label} holds one hold notice: {observed:?} in {snapshot}"
                    ));
                }
            }
        }
        Err(failure) => failures.push(failure),
    }
    failures.extend(drain.teardown());
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
