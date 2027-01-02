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
fn frame(script: &str, cwd: &Path) -> Vec<u8> {
    let bytes = |text: &str| Value::from(text.as_bytes().to_vec());
    let body = serde_json::to_vec(&json!({
        "v": 1,
        "argv": [bytes("/bin/sh"), bytes("-c"), bytes(script)],
        "env": [[bytes("PATH"), bytes("/usr/bin:/bin")]],
        "cwd": Value::from(cwd.as_os_str().as_encoded_bytes().to_vec()),
        "stdio": ["Null", "Null", "Null"],
        "ladder": {"Graceful": {"term_ms": 2000, "force_ms": 2000}},
    }))
    .expect("encode the launch request");
    let mut frame = (body.len() as u64).to_be_bytes().to_vec();
    frame.extend(body);
    frame
}

/// A spawned watchdog, or the shell that launched it, leading its own process group. Dropping
/// it before [`Fixture::finish`] kills the whole group and reaps the leader, so an early test
/// failure leaves neither the leader nor a watchdog the shell started.
struct Fixture(Option<Child>);

impl Fixture {
    /// Waits for the leader within the hang guard, killing its group if the guard passes.
    fn finish(mut self) -> Output {
        let mut child = self.0.take().expect("an unfinished fixture");
        let deadline = Instant::now() + HANG_GUARD;
        while child.try_wait().expect("poll the watchdog").is_none() {
            if Instant::now() > deadline {
                kill_group(&child);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().expect("collect the watchdog")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill_group(&child);
            let _ = child.wait();
        }
    }
}

fn kill_group(child: &Child) {
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: the leader is unreaped, so its group ID still names only this fixture's group.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
}

/// Starts `command` leading its own process group, with `inherit` kept open at their
/// descriptor numbers.
fn spawn_inheriting(mut command: Command, inherit: &[RawFd]) -> Fixture {
    let inherit = inherit.to_vec();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // SAFETY: the hook runs between fork and exec and only calls fcntl, which is
    // async-signal-safe, on the descriptors the child must inherit.
    unsafe {
        command.pre_exec(move || inherit.iter().try_for_each(|&fd| clear_cloexec(fd)));
    }
    Fixture(Some(command.spawn().expect("spawn the isolated watchdog")))
}

fn watchdog_command(root: &Path, endpoint: &str) -> Command {
    let mut command = isolated_command(Path::new(GDAEMON), root);
    command.arg("--child-watchdog").arg(endpoint);
    command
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
    let child = spawn_inheriting(
        watchdog_command(home.path(), &endpoint.as_raw_fd().to_string()),
        &[endpoint.as_raw_fd()],
    );
    drop(endpoint);
    owner
        .write_all(&frame("printf ran > provider-ran; exit 7", scratch.path()))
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
    let output = child.finish();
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

    // The private arm stays out of the public CLI. In `main`, only the panic hook
    // installation precedes watchdog dispatch, which comes before the environment scrub,
    // logging and Clap.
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
    let (_, body) = main
        .split_once("fn main() -> Result<()> {")
        .expect("locate gdaemon main body");
    let mut lines = body.lines().map(str::trim).filter(|line| !line.is_empty());
    assert_eq!(
        lines.next(),
        Some("gobby_daemon::panic_line::install();"),
        "main must install the panic hook before watchdog dispatch"
    );
    let dispatch = lines.next().unwrap_or_default();
    assert!(
        dispatch.contains("child::dispatch_watchdog()"),
        "watchdog dispatch must immediately follow panic hook installation, found `{dispatch}`"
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

    // Each case inherits the descriptor it names, so a refusal is the arm's own decision about
    // an open descriptor, never a lookup that fails because nothing was inherited.
    let socket = endpoint.as_raw_fd();
    let file = regular.as_raw_fd();
    let cases: [(&str, Vec<&str>, RawFd); 5] = [
        ("missing endpoint", vec![], socket),
        (
            "non-numeric endpoint",
            vec!["sentinel-endpoint-4471"],
            socket,
        ),
        ("standard descriptor", vec!["2"], socket),
        (
            "trailing argument",
            vec![fd.as_str(), "sentinel-extra-4471"],
            socket,
        ),
        (
            "descriptor that is not a socket",
            vec![regular_fd.as_str()],
            file,
        ),
    ];
    for (case, args, inherited) in cases {
        let mut command = isolated_command(Path::new(GDAEMON), home.path());
        command.arg("--child-watchdog").args(&args);
        let output = spawn_inheriting(command, &[inherited]).finish();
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
    let shell = spawn_inheriting(command, &[endpoint.as_raw_fd()]);
    foreign
        .write_all(&frame("printf ran > provider-ran", scratch.path()))
        .expect("send the foreign request");
    let output = shell.finish();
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

/// `body` with its length prefix.
fn framed(body: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(body).expect("encode the launch request");
    let mut frame = (body.len() as u64).to_be_bytes().to_vec();
    frame.extend(body);
    frame
}

#[test]
fn watchdog_rejects_unknown_version_without_launch() {
    let home = tempfile::tempdir().expect("isolated home");
    let scratch = tempfile::tempdir().expect("provider scratch");
    let marker = scratch.path().join("provider-ran");
    // Sends `body` to a fresh watchdog: its reply bytes and its output.
    let exchange = |body: &Value| {
        let (mut owner, endpoint) = UnixStream::pair().expect("watchdog channel");
        let child = spawn_inheriting(
            watchdog_command(home.path(), &endpoint.as_raw_fd().to_string()),
            &[endpoint.as_raw_fd()],
        );
        drop(endpoint);
        owner
            .write_all(&framed(body))
            .expect("send the launch request");
        owner
            .set_read_timeout(Some(HANG_GUARD))
            .expect("bound the reply read");
        let mut reply = Vec::new();
        let _ = owner.read_to_end(&mut reply);
        (reply, child.finish())
    };
    let mut body: Value =
        serde_json::from_slice(&frame("printf ran > provider-ran", scratch.path())[8..])
            .expect("decode the launch request");

    // Control: the request as the current wire writes it launches its provider.
    let (_, control) = exchange(&body);
    assert!(
        marker.exists(),
        "control: the current wire's request must launch its provider (status {:?})",
        control.status
    );
    std::fs::remove_file(&marker).expect("clear the control's marker");

    // The identical request at a version no watchdog speaks.
    body["v"] = json!(2);
    let (reply, output) = exchange(&body);
    assert_refused(&output, "an unknown protocol version");
    assert!(
        reply.is_empty(),
        "an unknown version must get no reply, got {} bytes",
        reply.len()
    );
    assert!(
        !scratch.path().join("provider-ran").exists(),
        "a request of an unknown version launched its provider"
    );
}
