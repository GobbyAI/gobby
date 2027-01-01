use super::{
    control_connection_at, recv_control, recv_response_with_id, send_control, sleep,
    spawn_native_terminal_with_id, temp_socket_dir, timeout, Duration, TestHost,
};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Output;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

const LOCAL_REF: &str = "3:11:7:1";
const REMOTE_REF: &str = "4:11:7:1";
const TERMINAL: &str = "150f5e36-7063-4d80-b355-64b4a50b72fc";
const STALE: &str = "e34391e0-e767-46d2-9463-82ef53a0faf7";

#[tokio::test]
async fn numeric_direct_write_holds_map_lock_until_host_acknowledges() {
    let dir = temp_socket_dir();
    let home = dir.path();
    let token = "fixture-control-token";
    std::fs::write(home.join("gterm-control.token"), token).unwrap();
    install_refs(home, "fixture-epoch", TERMINAL);
    let listener = UnixListener::bind(home.join("gterm-control.sock")).unwrap();
    let host = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut requests = BufReader::new(reader).lines();
        let exchanges = [
            (
                json!({"id": "1", "method": "hello", "control_token": token, "protocol_version": 1}),
                json!({"id": "1", "ok": true, "host_epoch": "fixture-epoch", "version": "fixture", "protocol_version": 1}),
            ),
            (
                json!({"id": "2", "method": "list"}),
                json!({"id": "2", "ok": true, "epoch": "fixture-epoch", "seq": 0, "terminals": [{
                    "terminal_id": TERMINAL, "host_terminal_id": "fixture-pane", "commit_state": "committed",
                    "observation_state": "live"
                }]}),
            ),
            (
                json!({"id": "3", "method": "write", "operation_seq": 1, "host_terminal_id": "fixture-pane",
                    "kind": "text", "encoding": "utf8-b64", "data": "bWFya2Vy", "submit": true}),
                json!({"id": "3", "ok": true, "written": true}),
            ),
        ];
        for (expected, reply) in exchanges {
            let line = requests.next_line().await.unwrap().unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), expected);
            let map_lock = std::fs::File::open(home.join("direct-pane-refs.lock")).unwrap();
            // SAFETY: map_lock owns a live descriptor for the duration of flock.
            let exclusive =
                unsafe { libc::flock(map_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(exclusive, -1, "map lock released before host reply");
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
            writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    };
    let args = ["send-keys", LOCAL_REF, "marker", "--direct", "--enter"];
    let (_, output) = timeout(Duration::from_secs(5), async {
        tokio::join!(host, client(home, &args))
    })
    .await
    .expect("direct write and host exchange complete");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let map_lock = std::fs::File::open(home.join("direct-pane-refs.lock")).unwrap();
    // SAFETY: map_lock owns a live descriptor for the duration of flock.
    assert_eq!(
        unsafe { libc::flock(map_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
}

fn install_refs(home: &Path, epoch: &str, terminal: &str) {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.join("direct-pane-refs.json"))
        .expect("create private test pane references");
    let references: Value = json!({
        "version": 1,
        "host_epoch": epoch,
        "local_node_ref": 3,
        "panes": { (LOCAL_REF): terminal }
    });
    writeln!(file, "{references}").expect("write test pane references");
}

async fn client(home: &Path, args: &[&str]) -> Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_gclient"));
    command
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .args(args)
        .kill_on_drop(true);
    let output = timeout(Duration::from_secs(3), command.output())
        .await
        .expect("gclient deadline")
        .expect("run isolated gclient");
    let token = std::fs::read(home.join("gterm-control.token")).expect("read test token");
    assert!(!token.is_empty(), "fixture token is empty");
    for stream in [&output.stdout, &output.stderr] {
        assert!(
            !stream
                .windows(token.len())
                .any(|window| window == token.as_slice()),
            "gclient exposed a host credential"
        );
    }
    output
}

/// Waits on the control socket until the pane holds `needle` `count` times. The host refuses a
/// capture while the pane still prints, and gclient does not name that refusal.
async fn wait_for_output(home: &Path, host_terminal_id: &str, needle: &str, count: usize) {
    let mut control = control_connection_at(home);
    timeout(Duration::from_secs(5), async {
        loop {
            send_control(
                &mut control,
                &json!({"method": "snapshot", "id": "settled", "host_terminal_id": host_terminal_id,
                    "mode": "text"}),
            );
            let reply = recv_response_with_id(&mut control, "settled");
            if reply["ok"] == true {
                let text = reply["text"].as_str().expect("snapshot text");
                if text.matches(needle).count() >= count {
                    return;
                }
            } else {
                assert_eq!(reply["error"], "capture_invalidated", "{reply}");
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("PTY output visible in the host snapshot");
}

async fn assert_captures(home: &Path, reference: &str, needle: &str) {
    let output = client(home, &["capture-pane", reference, "--direct"]).await;
    assert!(
        output.status.success(),
        "direct capture refused: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains(needle), "{text}");
}

#[tokio::test]
async fn both_reference_forms_capture_and_write_without_a_daemon() {
    let host = TestHost::spawn(&[]).await;
    let home = host.socket_dir();
    let (epoch, host_terminal_id) = spawn_native_terminal_with_id(home, TERMINAL);
    install_refs(home, &epoch, TERMINAL);
    wait_for_output(home, &host_terminal_id, "GCLIENT-NATIVE-READY", 1).await;
    for (reference, marker) in [(LOCAL_REF, "numeric-direct"), (TERMINAL, "uuid-direct")] {
        if reference == TERMINAL {
            std::fs::remove_file(home.join("direct-pane-refs.json")).unwrap();
            let refused = client(home, &["capture-pane", LOCAL_REF, "--direct"]).await;
            assert!(!refused.status.success());
            assert!(String::from_utf8_lossy(&refused.stderr).contains("local pane map"));
        }
        assert_captures(home, reference, "GCLIENT-NATIVE-READY").await;
        let output = client(
            home,
            &["send-keys", reference, marker, "--direct", "--enter"],
        )
        .await;
        assert!(
            output.status.success(),
            "direct write refused: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(TERMINAL));
        // The terminal echoes the line, then cat prints it.
        wait_for_output(home, &host_terminal_id, marker, 2).await;
        assert_captures(home, reference, marker).await;
    }
    // A subscriber joining after the commands gets the host's ordered write events.
    let mut control = control_connection_at(home);
    send_control(
        &mut control,
        &json!({"method": "subscribe_events", "id": "direct-replay", "since": 0}),
    );
    let ack = recv_response_with_id(&mut control, "direct-replay");
    assert_eq!(ack["ok"], true);
    assert_eq!(ack["gap"], false);
    for _ in 0..2 {
        let event = recv_control(&mut control);
        assert_eq!(event["event"], "control_write");
        assert_eq!(event["terminal_id"], TERMINAL);
    }
}

#[tokio::test]
async fn refuses_remote_and_stale_references() {
    let host = TestHost::spawn(&[]).await;
    let home = host.socket_dir();
    let (epoch, _) = spawn_native_terminal_with_id(home, TERMINAL);
    install_refs(home, &epoch, STALE);
    for (reference, diagnostic) in [(REMOTE_REF, "remote"), (LOCAL_REF, "live terminal")] {
        let capture = client(home, &["capture-pane", reference, "--direct"]).await;
        let write = client(
            home,
            &["send-keys", reference, "refused-marker", "--direct"],
        )
        .await;
        for output in [capture, write] {
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(diagnostic), "wrong refusal: {stderr}");
        }
    }
}

#[tokio::test]
async fn direct_capture_refuses_invalid_host_authentication() {
    let host = TestHost::spawn(&[]).await;
    let home = host.socket_dir();
    let (epoch, _) = spawn_native_terminal_with_id(home, TERMINAL);
    install_refs(home, &epoch, TERMINAL);
    std::fs::write(home.join("gterm-control.token"), "rejected-fixture-token")
        .expect("replace isolated host credential fixture");
    let output = client(home, &["capture-pane", LOCAL_REF, "--direct"]).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("authentication"), "wrong refusal: {stderr}");
}

#[tokio::test]
async fn without_direct_the_two_verbs_still_require_daemon_credentials() {
    let host = TestHost::spawn(&[]).await;
    let home = host.socket_dir();
    for args in [
        &["capture-pane", LOCAL_REF, "--token-file", "missing-token"][..],
        &[
            "send-keys",
            LOCAL_REF,
            "untouched-marker",
            "--token-file",
            "missing-token",
        ][..],
    ] {
        let output = client(home, args).await;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("token file missing-token"),
            "wrong refusal: {stderr}"
        );
    }
}
