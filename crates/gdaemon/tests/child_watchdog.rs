//! The private child watchdog arm: `gdaemon --child-watchdog <endpoint>` runs before any daemon
//! startup work (environment scrub, logging, re-exec capture, Clap) and refuses a malformed or
//! foreign invocation with a fixed exit status and no output.
//!
//! Every child runs in an isolated temporary home; the provider the watchdog launches is a
//! `/bin/sh` one-liner that writes a marker into its own scratch directory.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::common::fixture_isolation::isolated_command;

const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
/// The fixed exit status of every refused watchdog invocation.
const REFUSED: i32 = 64;
/// Bounds a wait for a child that should already have finished; never an asserted duration.
const HANG_GUARD: Duration = Duration::from_secs(20);

fn clear_cloexec(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: F_GETFD/F_SETFD only read and write the descriptor flags of `fd`.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// One launch request on the current wire: an eight-byte big-endian length, then the body.
fn frame(owner: u32, script: &str, cwd: &Path) -> Vec<u8> {
    let bytes = |text: &str| Value::from(text.as_bytes().to_vec());
    let body = serde_json::to_vec(&json!({
        "owner": owner,
        "argv": [bytes("/bin/sh"), bytes("-c"), bytes(script)],
        "env": [[bytes("PATH"), bytes("/usr/bin:/bin")]],
        "cwd": Value::from(cwd.as_os_str().as_encoded_bytes().to_vec()),
    }))
    .expect("encode the launch request");
    let mut frame = (body.len() as u64).to_be_bytes().to_vec();
    frame.extend(body);
    frame
}

/// Starts `command` with `endpoint` inherited at its own descriptor number.
fn spawn_with_endpoint(mut command: Command, endpoint: &UnixStream) -> Child {
    let fd = endpoint.as_raw_fd();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the hook runs between fork and exec and only calls fcntl, which is
    // async-signal-safe, on the descriptor the child must inherit.
    unsafe {
        command.pre_exec(move || clear_cloexec(fd));
    }
    command.spawn().expect("spawn the isolated watchdog")
}

fn watchdog_command(root: &Path, endpoint: &str) -> Command {
    let mut command = isolated_command(Path::new(GDAEMON), root);
    command.arg("--child-watchdog").arg(endpoint);
    command
}

fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + HANG_GUARD;
    while child.try_wait().expect("poll the watchdog").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("collect the watchdog")
}

/// Every entry under `root` except the `tmp` directory `isolated_command` creates, which must
/// itself stay empty.
fn startup_effects(root: &Path) -> Vec<PathBuf> {
    let mut effects = Vec::new();
    for entry in std::fs::read_dir(root).expect("list the isolated home") {
        let path = entry.expect("read an isolated home entry").path();
        if path.file_name().is_some_and(|name| name == "tmp") {
            let inner = std::fs::read_dir(&path).expect("list the child's TMPDIR");
            effects.extend(inner.map(|entry| entry.expect("read a TMPDIR entry").path()));
        } else {
            effects.push(path);
        }
    }
    effects
}

fn assert_refused(output: &Output, case: &str) {
    assert_eq!(
        output.status.code(),
        Some(REFUSED),
        "{case}: the watchdog arm must refuse with its fixed status"
    );
    assert!(
        output.stdout.is_empty(),
        "{case}: a refusal writes no stdout"
    );
    assert!(
        output.stderr.is_empty(),
        "{case}: a refusal writes no stderr, so no endpoint or request field leaks"
    );
}

#[test]
fn watchdog_dispatch_precedes_daemon_startup() {
    let home = tempfile::tempdir().expect("isolated home");
    let scratch = tempfile::tempdir().expect("provider scratch");
    let (mut owner, endpoint) = UnixStream::pair().expect("watchdog channel");
    let child = spawn_with_endpoint(
        watchdog_command(home.path(), &endpoint.as_raw_fd().to_string()),
        &endpoint,
    );
    drop(endpoint);
    owner
        .write_all(&frame(
            std::process::id(),
            "printf ran > provider-ran; exit 7",
            scratch.path(),
        ))
        .expect("send the launch request");
    owner
        .set_read_timeout(Some(HANG_GUARD))
        .expect("bound the reply read");
    let mut reply = Vec::new();
    let mut byte = [0_u8; 1];
    while let Ok(1) = owner.read(&mut byte) {
        if byte[0] == b'\n' {
            break;
        }
        reply.push(byte[0]);
    }
    let output = finish(child);
    let reply: Option<Value> = serde_json::from_slice(&reply).ok();
    assert!(
        reply
            .as_ref()
            .and_then(|reply| reply.get("Spawned"))
            .and_then(|spawned| spawned.get("pid"))
            .is_some_and(Value::is_i64),
        "the private arm must complete a real launch handshake, got {reply:?} (status {:?})",
        output.status
    );
    assert_eq!(
        std::fs::read(scratch.path().join("provider-ran")).ok(),
        Some(b"ran".to_vec()),
        "the provider must run in the admitted directory"
    );
    assert_eq!(
        output.status.code(),
        Some(7),
        "the watchdog must supervise the provider to its exit and report its status"
    );
    assert_eq!(
        startup_effects(home.path()),
        Vec::<PathBuf>::new(),
        "the watchdog must not log, lock, write configuration or touch a schema"
    );

    // Regression guards: the private arm is not part of the public CLI, and the first statement
    // of `main` is the dispatch, ahead of the environment scrub, logging and Clap.
    let help = isolated_command(Path::new(GDAEMON), home.path())
        .arg("--help")
        .output()
        .expect("run gdaemon --help");
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("schema") && help.contains("serve"), "{help}");
    assert!(
        !help.contains("watchdog"),
        "help must not list the private arm: {help}"
    );
    let main = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs"))
        .expect("read gdaemon main.rs");
    let first = main
        .split_once("fn main() -> Result<()> {")
        .and_then(|(_, body)| body.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or_default();
    assert!(
        first.contains("child::"),
        "main's first statement must be the watchdog dispatch, found `{first}`"
    );
}

#[test]
fn watchdog_rejects_bad_or_foreign_endpoint() {
    let home = tempfile::tempdir().expect("isolated home");
    let scratch = tempfile::tempdir().expect("provider scratch");
    let (_owner, endpoint) = UnixStream::pair().expect("watchdog channel");
    let fd = endpoint.as_raw_fd().to_string();
    let regular = std::fs::File::create(scratch.path().join("not-a-socket")).expect("plain file");
    let regular_fd = regular.as_raw_fd().to_string();

    let cases: [(&str, Vec<&str>); 5] = [
        ("missing endpoint", vec![]),
        ("non-numeric endpoint", vec!["sentinel-endpoint-4471"]),
        ("standard descriptor", vec!["2"]),
        (
            "trailing argument",
            vec![fd.as_str(), "sentinel-extra-4471"],
        ),
        ("descriptor that is not a socket", vec![regular_fd.as_str()]),
    ];
    for (case, args) in cases {
        let mut command = isolated_command(Path::new(GDAEMON), home.path());
        command.arg("--child-watchdog").args(&args);
        let output = finish(spawn_with_endpoint(command, &endpoint));
        assert_refused(&output, case);
    }

    // A foreign peer: the socket's other end belongs to this test, while the watchdog's parent is
    // a shell that stays alive until the watchdog returns. The request names the shell as owner,
    // so only a kernel peer check can refuse it.
    let (mut foreign, endpoint) = UnixStream::pair().expect("foreign channel");
    let mut command = Command::new("/bin/sh");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .env("GOBBY_HOME", home.path())
        .current_dir(home.path())
        .arg("-c")
        .arg(r#""$0" --child-watchdog "$1"; exit $?"#)
        .arg(GDAEMON)
        .arg(endpoint.as_raw_fd().to_string());
    let shell = spawn_with_endpoint(command, &endpoint);
    foreign
        .write_all(&frame(
            shell.id(),
            "printf ran > provider-ran",
            scratch.path(),
        ))
        .expect("send the foreign request");
    let output = finish(shell);
    assert!(
        !scratch.path().join("provider-ran").exists(),
        "a foreign peer's request must never launch a provider"
    );
    assert_refused(&output, "foreign peer");
    assert_eq!(
        startup_effects(home.path()),
        Vec::<PathBuf>::new(),
        "no refusal may start the daemon"
    );
}
