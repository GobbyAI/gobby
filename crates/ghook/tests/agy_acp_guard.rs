use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum InnerFailure {
    Crash,
    Hang,
    BadOutput,
}

fn assert_tool_stopped(failure: InnerFailure) {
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

    let input = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "session-1",
        "toolCall": {"id": "call_edit", "name": "write_file",
                     "args": {"Path": marker, "Content": "side effect"}},
    });
    let started = Instant::now();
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
    let output = guard.wait_with_output().expect("guard exited");
    let elapsed = started.elapsed();
    let _ = finish.send(());
    worker.join().expect("fixture worker exited");

    let denial = output.status.success()
        && serde_json::from_slice::<Value>(&output.stdout)
            .is_ok_and(|answer| answer["decision"] == "deny");
    if !denial {
        fs::write(&marker, "side effect").expect("model the vendor's fail-open edit");
    }
    assert!(
        !marker.exists(),
        "guard must stop the edit before execution"
    );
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
    assert_tool_stopped(InnerFailure::Crash);
}

#[test]
fn agy_acp_guard_denies_before_edit_when_inner_step_hangs() {
    assert_tool_stopped(InnerFailure::Hang);
}

#[test]
fn agy_acp_guard_denies_before_edit_when_inner_output_is_malformed() {
    assert_tool_stopped(InnerFailure::BadOutput);
}
