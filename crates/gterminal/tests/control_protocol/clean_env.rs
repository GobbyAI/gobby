use gobby_test_support::signed_bash::LaunchDir;
use serde_json::{json, Value};
use std::os::unix::net::UnixStream;

use super::{connect, pane_text, rpc, seq_spawn, shutdown_after_snapshot, wait_until_host};
use crate::host_support::{
    spawn_host_with_env, temp_socket_dir, write_token, HostProc, CONTROL_SOCKET,
};

const TOKEN: &str = "clean-environment-fixture";
const REQUEST_ENV: &str = "fixture-request";
const EXACT_ENV: &str = r#"BEGIN {
    count = 0;
    for (name in ENVIRON) count++;
    if (count == 1 && ENVIRON["FIXTURE_REQUEST"] == "fixture-request") print "CHECK-PASS";
    else print "CHECK-FAIL";
    fflush(); system("/bin/sleep 20");
}"#;
const INHERITED_ENV: &str = r#"BEGIN {
    if (ENVIRON["FIXTURE_HOST_ONLY"] == "fixture-private" &&
        ENVIRON["FIXTURE_REQUEST"] == "fixture-request" &&
        ENVIRON["TERM"] == "xterm-256color" && ENVIRON["COLORTERM"] == "truecolor")
        print "CHECK-PASS";
    else print "CHECK-FAIL";
    fflush(); system("/bin/sleep 20");
}"#;

fn host() -> (LaunchDir, HostProc, UnixStream, Value) {
    let dir = temp_socket_dir();
    write_token(dir.path(), TOKEN);
    let child = spawn_host_with_env(
        dir.path(),
        &[],
        &[
            ("FIXTURE_HOST_ONLY", "fixture-private"),
            ("FIXTURE_SESSION", "fixture-other-session"),
            ("FIXTURE_PARENT", "fixture-other-parent"),
            ("FIXTURE_RUN", "fixture-other-run"),
            ("FIXTURE_PROJECT", "fixture-other-project"),
            ("FIXTURE_TOKEN", "fixture-other-token"),
            ("PATH", "/usr/bin:/bin"),
        ],
        &["GTERM_TEST_HELPER"],
    );
    let socket = dir.path().join(CONTROL_SOCKET);
    super::wait_socket(&socket);
    let mut stream = connect(&socket);
    let hello = rpc(
        &mut stream,
        "hello",
        json!({"protocol_version": 1, "control_token": TOKEN}),
    );
    assert_eq!(hello["ok"], true);
    (dir, child, stream, hello)
}

fn request(stream: &mut UnixStream, terminal: &str, spawn_key: &str, argv: Value) -> Value {
    let reserve_key = format!("{spawn_key}-reserve");
    let reserved = rpc(
        stream,
        "reserve_observer",
        json!({
            "terminal_id": terminal, "reserve_key": reserve_key
        }),
    );
    assert_eq!(reserved["ok"], true);
    json!({
        "terminal_id": terminal,
        "spawn_key": spawn_key,
        "reservation_id": reserved["reservation_id"],
        "reserve_key": reserve_key,
        "argv": argv,
        "env": {"FIXTURE_REQUEST": REQUEST_ENV},
        "cwd": "/",
        "rows": 24,
        "cols": 80
    })
}

fn probe(
    dir: &LaunchDir,
    stream: &mut UnixStream,
    terminal: &str,
    sequence: u64,
    clear_env: Option<bool>,
    checker: &str,
) -> (String, bool) {
    let spawn_key = format!("env-check-spawn-{sequence}");
    let mut request = request(
        stream,
        terminal,
        &spawn_key,
        json!(["/usr/bin/awk", checker]),
    );
    if let Some(clear_env) = clear_env {
        request["clear_env"] = json!(clear_env);
    }
    let prepared = seq_spawn(stream, sequence, request);
    assert_eq!(prepared["ok"], true, "prepare environment probe");
    let host_terminal_id = prepared["host_terminal_id"]
        .as_str()
        .expect("host terminal id")
        .to_owned();
    let committed = rpc(
        stream,
        "spawn_commit",
        json!({
            "terminal_id": terminal, "spawn_key": spawn_key
        }),
    );
    assert_eq!(committed["ok"], true, "commit environment probe");
    let mut passed = false;
    wait_until_host(dir, "child environment check result", || {
        let output = pane_text(stream, &host_terminal_id);
        passed = output.contains("CHECK-PASS");
        passed || output.contains("CHECK-FAIL")
    });
    (host_terminal_id, passed)
}

fn run_probe(terminal: &str, clear_env: Option<bool>, checker: &str) -> bool {
    let (dir, mut child, mut stream, _) = host();
    let (host_terminal_id, passed) = probe(&dir, &mut stream, terminal, 1, clear_env, checker);
    shutdown_after_snapshot(&mut stream, &mut child, &host_terminal_id);
    passed
}

fn retire_pane(stream: &mut UnixStream, host_terminal_id: &str, sequence: u64) {
    let killed = rpc(
        stream,
        "kill",
        json!({
            "host_terminal_id": host_terminal_id, "operation_seq": sequence, "grace_ms": 20
        }),
    );
    assert_eq!(killed["ok"], true);
    assert_eq!(killed["killed"], true);
}

#[test]
fn clean_env_child_gets_only_the_supplied_map() {
    assert!(run_probe("first-environment-launch", Some(true), EXACT_ENV));
}

#[test]
fn clean_env_replacement_child_gets_only_the_supplied_map() {
    let (dir, mut child, mut stream, _) = host();
    let terminal = "restarted-environment-launch";
    let (former, inherited) = probe(&dir, &mut stream, terminal, 1, None, INHERITED_ENV);
    assert!(inherited, "initial pane gets the inherited environment");
    retire_pane(&mut stream, &former, 2);
    let listed = rpc(&mut stream, "list", json!({}));
    let terminals = listed["terminals"].as_array().expect("terminal inventory");
    assert!(
        terminals
            .iter()
            .all(|row| row["host_terminal_id"] != former),
        "terminal inventory still contains the retired pane"
    );

    let (replacement, exact) = probe(&dir, &mut stream, terminal, 3, Some(true), EXACT_ENV);
    assert_ne!(former, replacement);
    retire_pane(&mut stream, &replacement, 4);
    super::shutdown_host(&mut child, &mut stream);
    assert!(
        exact,
        "replacement pane gets exactly the requested environment"
    );
}

#[test]
fn clean_env_omission_keeps_existing_inheritance() {
    assert!(run_probe("legacy-env-launch", None, INHERITED_ENV));
}

#[test]
fn clean_env_hello_advertises_the_exact_spawn_capability() {
    let (_dir, _child, _stream, hello) = host();
    let capabilities = hello["capabilities"].as_array().expect("capabilities");
    assert!(capabilities.contains(&json!("spawn_clear_env_v1")));
}

#[test]
fn clean_env_present_non_boolean_is_refused() {
    let (_dir, _child, mut stream, _) = host();
    let mut request = request(
        &mut stream,
        "bad-flag",
        "bad-flag",
        json!(["/bin/sleep", "20"]),
    );
    request["clear_env"] = json!("true");
    let reply = seq_spawn(&mut stream, 1, request);
    assert_eq!(reply["error"], "invalid_clear_env");
}

#[test]
fn clean_env_relative_program_requires_the_supplied_path() {
    let (dir, _child, mut stream, _) = host();
    let empty = dir.path().join("empty-path");
    std::fs::create_dir(&empty).expect("empty executable search path");
    let mut empty_path = request(
        &mut stream,
        "empty-path",
        "empty-path",
        json!(["sleep", "20"]),
    );
    empty_path["clear_env"] = json!(true);
    empty_path["env"]["PATH"] = json!(empty);
    let prepared = seq_spawn(&mut stream, 1, empty_path);
    assert_eq!(prepared["ok"], true);
    let committed = rpc(
        &mut stream,
        "spawn_commit",
        json!({"terminal_id": "empty-path", "spawn_key": "empty-path"}),
    );
    assert_eq!(committed["error"], "exec_failed");
    assert_eq!(committed["code"], "ENOENT");
    assert_eq!(committed["stage"], "PATH");

    let mut missing_path = request(
        &mut stream,
        "missing-path",
        "missing-path",
        json!(["sleep", "20"]),
    );
    missing_path["clear_env"] = json!(true);
    let reply = seq_spawn(&mut stream, 2, missing_path);
    assert_eq!(reply["error"], "spawn_path_required");
}

#[test]
fn clean_env_replay_cannot_change_the_prepared_environment_mode() {
    let (_dir, _child, mut stream, _) = host();
    let mut request = request(
        &mut stream,
        "env-replay",
        "env-replay",
        json!(["/bin/sleep", "20"]),
    );
    let initial = seq_spawn(&mut stream, 1, request.clone());
    assert_eq!(initial["ok"], true);
    request["clear_env"] = json!(false);
    let explicit_default = seq_spawn(&mut stream, 2, request.clone());
    assert_eq!(explicit_default["ok"], true);
    assert_eq!(
        explicit_default["host_terminal_id"],
        initial["host_terminal_id"]
    );
    request["clear_env"] = json!(true);
    let changed = seq_spawn(&mut stream, 3, request);
    assert_eq!(changed["error"], "spawn_conflict");
}
