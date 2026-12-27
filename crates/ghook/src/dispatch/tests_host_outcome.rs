use std::io::{BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;

use super::{Args, run_gobby_owned};

const CHILD_SOURCE: &str = "GHOOK_TEST_ADMISSION_CHILD_SOURCE";

#[test]
fn dispatch_probe() {
    let Ok(source) = std::env::var(CHILD_SOURCE) else {
        return;
    };
    let args = Args::parse_from([
        "ghook",
        "--gobby-owned",
        "--cli",
        &source,
        "--type",
        "PreToolUse",
    ]);
    let expected = if source == "git" { 2 } else { 0 };
    assert_eq!(run_gobby_owned(&args), ExitCode::from(expected));
}

fn refused_dispatch(source: &str) -> usize {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("machine_id"), "fixture-machine\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "dispatch::tests_host_outcome::dispatch_probe",
            "--nocapture",
        ])
        .current_dir(home.path())
        .env_clear()
        .env(CHILD_SOURCE, source)
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_DAEMON_URL", format!("http://{address}"))
        .env("GOBBY_IS_SPAWNED_AGENT", "1")
        .env("GOBBY_PROJECT_ID", "fixture-project")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"fixture-session","tool_name":"fixture"}"#)
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!("hook did not reach the front door: {error}; {output:?}");
            }
        }
    };
    // The listener polls, but accepted sockets may inherit its nonblocking mode.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    const REQUEST_PREFIX: &[u8] = b"POST /api/hooks/execute ";
    let mut request_prefix = [0; REQUEST_PREFIX.len()];
    BufReader::new(&mut stream)
        .read_exact(&mut request_prefix)
        .unwrap();
    assert_eq!(&request_prefix, REQUEST_PREFIX);
    let body = r#"{"status":"unavailable","backend":{"state":"starting","admission":{"state":"pending"}}}"#;
    write!(
        stream,
        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ).unwrap();
    drop(stream);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "hook probe failed: {output:?}");

    let inbox = home.path().join("hooks/inbox");
    if !inbox.exists() {
        return 0;
    }
    std::fs::read_dir(inbox)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "json")
        })
        .count()
}

#[test]
fn admission_refusal_leaves_no_live_tool_call_to_replay() {
    assert_eq!(refused_dispatch("codex"), 0);
}

#[test]
fn admission_refusal_fails_a_synchronous_git_verdict_without_an_inbox_file() {
    assert_eq!(refused_dispatch("git"), 0);
}
