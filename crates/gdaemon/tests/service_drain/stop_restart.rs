//! `gobby stop` and `gobby restart` against a Rust-mode worker. The CLI takes the admin routes,
//! which Python serves: the stop runs Python's own shutdown sequence in the worker, any frame that
//! reached the stopping worker is answered `worker_unusable` and runs nothing, and a restart
//! reaches a new open generation.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gobby_core::capability_signing_key::{
    capability_signing_key_path, read_capability_signing_key,
};
use gobby_core::local_token::AGENT_API_TOKEN_ENV;
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token};
use gobby_test_support::full_daemon::pid_alive;
use gobby_test_support::http_sender::post_json;
use serde_json::{Value, json};

use super::{
    Drain, assert_clean, case, gobby_cli, http_stop_frame_failures, start, test_hub, wait_until,
};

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
    let body = json!({
        "schema_version": 1,
        "hook_type": "stop",
        "source": "claude",
        "critical": false,
        "response_capability": "hook-response.v1",
        "input_data": {
            "session_id": drain.external_ids["listener"],
            "hook_event_name": "Stop",
            "machine_id": drain.machine_id,
            "terminal_context": {"gobby_session_id": drain.session_ids["listener"]},
        },
    });
    let url = format!("{}/api/hooks/execute", drain.daemon.front_door());
    post_json(&url, Some(drain.daemon.operator_key()), &body)
        .unwrap_or_else(|error| (0, json!({"transport": error.to_string()})))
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
        json!({"park": {"step": "stop_hook_grace", "mode": "yield", "release": true}}),
    );
    let mut drain = start(&drain).expect("start");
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
        let (status, body) = stop_hook(&drain);
        phases.push(("stop hook answered", began.elapsed()));
        if status != 200 {
            failures.push(format!(
                "a Stop hook in the grace is forwarded and served: {status} {body}"
            ));
        }
        let listener = drain.session_ids["listener"].clone();
        let dispatched = drain.stop_hooks();
        if dispatched != [listener.clone()] {
            failures.push(format!(
                "the worker's hook manager dispatched the Stop hook for {listener} once: \
                 {dispatched:?}; the hook route answered {status} {body}"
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
    assert_clean(&failures);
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
        json!({"park": {"step": "admission_closed", "mode": "yield", "release": true}}),
    );
    let mut drain = start(&drain).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served() {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let stop = cli_thread(&drain, "stop");
    if let Err(failure) = drain.wait_parked("the admission close") {
        failures.push(failure);
    } else {
        for (name, (status, body)) in [
            ("a Stop hook", stop_hook(&drain)),
            ("a write", send_message(&drain)),
        ] {
            if status != 503 || body["code"] != json!("shutdown_in_progress") {
                failures.push(format!(
                    "{name} after the admission close gets the worker's shutdown refusal: \
                     {status} {body}"
                ));
            }
        }
        if let Err(failure) = drain.release() {
            failures.push(failure);
        }
    }
    if let Err(failure) = drain.wait_daemon_exit() {
        failures.push(failure);
    }
    if let Err(failure) = join(stop) {
        failures.push(failure);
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
    assert_clean(&failures);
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
) -> Result<Vec<u8>, String> {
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
    if !output.status.success() {
        return Err(format!(
            "ghook {hook_type} exited with {} (stdout {} bytes, stderr {} bytes)",
            output.status,
            output.stdout.len(),
            output.stderr.len()
        ));
    }
    Ok(output.stdout)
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
    let expected = json!({"error": "Daemon is shutting down", "code": "shutdown_in_progress"});
    let url = format!("{}/api/hooks/execute", drain.daemon.front_door());
    let (status, _) = post_json(&url, None, &json!({})).map_err(|error| error.to_string())?;
    if status != 401 {
        return Err(format!(
            "an unauthenticated execute gets the existing 401, got {status}"
        ));
    }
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
        let output = run_ghook(drain, root.path(), "PreToolUse", hook, false)?;
        let verdict: Value = serde_json::from_slice(&output)
            .map_err(|error| format!("parse ghook verdict: {error}"))?;
        if verdict["hookSpecificOutput"]["permissionDecision"] != json!("deny") {
            return Err(format!("the host denies the tool with spawned={spawned}"));
        }
        let failures = fixture_inbox_json(&inbox.join("failures"))?;
        let [failure] = failures.as_slice() else {
            return Err(format!(
                "expected one failure artifact with spawned={spawned}"
            ));
        };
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
                "ghook must observe the exact HTTP shutdown refusal with spawned={spawned}: \
                 status_code={status}, failure_kind={kind}, error_equal={error_equal}, \
                 code_equal={code_equal}, code={code}"
            ));
        }
        if !fixture_inbox_json(&inbox)?.is_empty() {
            return Err(format!(
                "a refused live decision produces no spool entry with spawned={spawned}"
            ));
        }
        run_ghook(drain, root.path(), "SessionEnd", hook, true)?;
        let envelopes = fixture_inbox_json(&inbox)?;
        if envelopes.len() != 1 || envelopes[0]["hook_type"] != json!("SessionEnd") {
            return Err(format!(
                "only the enqueue-only control spools under the fixture root with spawned={spawned}"
            ));
        }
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
        json!({"park": {"step": "admission_closed", "mode": "yield", "release": true}}),
    );
    spec["seed"]["runs"] = json!([{
        "label": "hook-seat",
        "agent_name": "fixture-hook-seat",
        "status": "queued",
        "resume_metadata": {},
        "terminal": null,
        "age_minutes": 0,
    }]);
    let mut drain = start(&spec).expect("start");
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
    let stop = cli_thread(&drain, "stop");
    match drain.wait_parked("the admission close") {
        Ok(()) => {
            if let Err(failure) = check_held_tool_decisions(&drain, &project_id, &spawned) {
                failures.push(failure);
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
    assert_clean(&failures);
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
    assert_clean(&failures);
}
