use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum InnerFailure {
    Crash,
    Hang,
    BadOutput,
}

fn run_guard(socket: &Path, input: &Value) -> Output {
    let mut guard = Command::new(env!("CARGO_BIN_EXE_ghook"))
        .env_clear()
        .arg("agy-acp-guard")
        .arg("--receipt-socket")
        .arg(socket)
        .args(["--deadline-ms", "250"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start guard against fixture only");
    let write = guard
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes());
    if let Err(error) = write {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    guard.wait_with_output().expect("guard exited")
}

fn edit_request(path: &Path) -> Value {
    json!({
        "hookEventName": "PreToolUse",
        "conversationId": "session-1",
        "rootConversationId": "session-1",
        "toolCall": {"id": "call_edit", "name": "write_file",
                     "args": {"Path": path, "Content": "side effect"}},
    })
}

fn decision(output: &Output) -> Option<Value> {
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).ok())
        .flatten()
}

fn assert_tool_stopped(failure: InnerFailure, tool: &str) {
    let temp = tempfile::tempdir().expect("private fixture directory");
    let socket = temp.path().join("receipt.sock");
    let marker = temp.path().join("effect");
    let listener = UnixListener::bind(&socket).expect("bind fixture receipt socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).expect("restrict socket");
    listener
        .set_nonblocking(true)
        .expect("poll fixture listener");

    let (accepted, reached_inner) = std::sync::mpsc::channel();
    let (finish, finished) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let mut stream = BufReader::new(stream);
                    stream
                        .get_ref()
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut receipt = String::new();
                    if stream.read_line(&mut receipt).is_err() || receipt.is_empty() {
                        return;
                    }
                    accepted.send(()).unwrap();
                    match failure {
                        InnerFailure::Crash => {}
                        InnerFailure::Hang => {
                            let _ = finished.recv_timeout(Duration::from_secs(5));
                        }
                        InnerFailure::BadOutput => {
                            stream.get_mut().write_all(b"malformed reply\n").unwrap();
                        }
                    }
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if finished.try_recv().is_ok() || Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("fixture accept: {error}"),
            }
        }
    });

    let mut input = edit_request(&marker);
    input["toolCall"]["name"] = json!(tool);
    match tool {
        "search_web" => input["toolCall"]["args"] = json!({"query": "fixture query"}),
        "invoke_subagent" => {
            input["toolCall"]["args"] =
                json!({"Prompt": "fixture", "Role": "fixture", "TypeName": "fixture"});
        }
        _ => {}
    }
    let started = Instant::now();
    let output = run_guard(&socket, &input);
    let elapsed = started.elapsed();
    let _ = finish.send(());
    worker.join().expect("fixture worker exited");

    let denial = decision(&output).is_some_and(|answer| answer["decision"] == "deny");
    if !denial {
        fs::write(&marker, "side effect").expect("model the vendor's fail-open edit");
    }
    assert!(!marker.exists(), "guard must stop {tool} before execution");
    assert!(
        reached_inner.try_recv().is_ok(),
        "the fixture must exercise the inner step"
    );
    if matches!(failure, InnerFailure::Hang) {
        assert!(
            elapsed < Duration::from_secs(4),
            "the guard waited for the fixture to close"
        );
    }
}

#[test]
fn agy_acp_guard_denies_before_edit_when_inner_step_crashes() {
    assert_tool_stopped(InnerFailure::Crash, "write_file");
}

#[test]
fn agy_acp_guard_denies_before_edit_when_inner_step_hangs() {
    assert_tool_stopped(InnerFailure::Hang, "write_file");
}

#[test]
fn agy_acp_guard_denies_before_edit_when_inner_output_is_malformed() {
    assert_tool_stopped(InnerFailure::BadOutput, "write_file");
}

#[test]
fn agy_acp_guard_denies_web_search_when_the_inner_step_hangs() {
    assert_tool_stopped(InnerFailure::Hang, "search_web");
}

#[test]
fn agy_acp_guard_denies_subagent_when_the_inner_step_crashes() {
    assert_tool_stopped(InnerFailure::Crash, "invoke_subagent");
}

#[test]
fn agy_acp_guard_denies_without_a_receipt_host() {
    let temp = tempfile::tempdir().expect("fixture directory");
    let output = run_guard(
        &temp.path().join("absent.sock"),
        &edit_request(&temp.path().join("effect")),
    );
    assert_eq!(
        decision(&output).map(|answer| answer["decision"].clone()),
        Some(json!("deny"))
    );
}

#[test]
fn agy_acp_guard_forces_an_ask_for_a_registered_receipt() {
    let temp = tempfile::tempdir().expect("fixture directory");
    let socket = temp.path().join("receipt.sock");
    let listener = UnixListener::bind(&socket).expect("bind receipt socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).expect("restrict socket");
    let input = edit_request(&temp.path().join("effect"));
    let guard_input = input.clone();
    let guard_socket = socket.clone();
    let guard = thread::spawn(move || run_guard(&guard_socket, &guard_input));
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline && !guard.is_finished(),
                    "guard never registered the receipt"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("fixture accept: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).expect("read guard receipt");
    let receipt: Value = serde_json::from_str(&line).expect("decode receipt");
    assert_eq!(receipt["toolCall"], input["toolCall"]);
    assert_eq!(receipt["conversationId"], input["conversationId"]);
    assert_eq!(receipt["rootConversationId"], input["rootConversationId"]);
    stream
        .get_mut()
        .write_all(b"{\"registered\":true}\n")
        .expect("acknowledge receipt");
    let output = guard.join().expect("guard thread exited");
    assert_eq!(
        decision(&output).map(|answer| answer["decision"].clone()),
        Some(json!("force_ask"))
    );
}
