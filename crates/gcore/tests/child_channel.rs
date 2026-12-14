//! Watchdog channel admission: the watchdog proves its peer is the process that launched it
//! before it reads any byte of a request, and bounds a request at 16 MiB before it reads or
//! allocates the body (`src/gobby/worker/channel.py:37-38`, `acp/transport.rs:14-15`).
//!
//! The watchdog runs through the ACP fixture binary's private dispatch
//! (`GOBBY_TEST_ACP_SUPERVISOR`). "Zero reads" is observed as state: bytes the test queued on
//! the watchdog's end of the socket are still queued after the watchdog exits.

#![cfg(unix)]

use std::io::Write;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The inclusive request ceiling.
const FRAME_LIMIT: u64 = 16 * 1024 * 1024;
/// The fixed exit status of a refused watchdog.
const REFUSED: i32 = 64;
/// Bounds a wait for a child that should already have finished; never an asserted duration.
const HANG_GUARD: Duration = Duration::from_secs(20);
/// Bytes queued after a header; they stay queued when the body is never read.
const TRAILER: [u8; 64] = [0x5a; 64];

fn watchdog() -> PathBuf {
    PathBuf::from(std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR").expect(
        "GOBBY_TEST_ACP_SUPERVISOR names the acp_supervisor_fixture test binary; cargo nextest \
         sets it through the gcore-child-fixtures setup script in .config/nextest.toml",
    ))
}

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

/// Bytes queued for reading on `socket`.
fn queued(socket: &UnixStream) -> usize {
    let mut pending: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int into a valid local.
    let read = unsafe { libc::ioctl(socket.as_raw_fd(), libc::FIONREAD, &raw mut pending) };
    assert_eq!(read, 0, "FIONREAD on the watchdog's end");
    usize::try_from(pending).expect("a non-negative queue length")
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

/// A spawned watchdog, or the shell that launched it, leading its own process group. Dropping
/// it before [`Fixture::finish`] kills the whole group and reaps the leader, so an early test
/// failure leaves neither the leader nor a watchdog the shell started.
struct Fixture(Option<Child>);

impl Fixture {
    fn id(&self) -> u32 {
        self.0.as_ref().map_or(0, Child::id)
    }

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
/// descriptor numbers. The test keeps its own copies, so a socket's queue outlives the watchdog.
fn spawn_inheriting(mut command: Command, inherit: &[RawFd]) -> Fixture {
    let inherit = inherit.to_vec();
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // SAFETY: the hook runs between fork and exec and only calls fcntl, which is
    // async-signal-safe, on the descriptors the child must inherit.
    unsafe {
        command.pre_exec(move || inherit.iter().try_for_each(|&fd| clear_cloexec(fd)));
    }
    Fixture(Some(command.spawn().expect("spawn the watchdog")))
}

fn direct(endpoint: &UnixStream) -> Fixture {
    let mut command = Command::new(watchdog());
    command
        .arg("--acp-supervisor")
        .arg(endpoint.as_raw_fd().to_string());
    spawn_inheriting(command, &[endpoint.as_raw_fd()])
}

#[test]
fn watchdog_checks_owner_before_reading_frame() {
    let scratch = tempfile::tempdir().expect("provider scratch");
    // The socket's other end belongs to this test; the watchdog's parent is a shell that stays
    // alive until the watchdog returns. The request names the shell as its owner, so only a
    // check of the kernel's peer identity can refuse it.
    let (mut foreign, endpoint) = UnixStream::pair().expect("watchdog channel");
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(r#""$0" --acp-supervisor "$1"; exit $?"#)
        .arg(watchdog())
        .arg(endpoint.as_raw_fd().to_string());
    let shell = spawn_inheriting(command, &[endpoint.as_raw_fd()]);
    let request = frame(shell.id(), "printf ran > provider-ran", scratch.path());
    foreign
        .write_all(&request)
        .expect("queue the foreign request");
    let output = shell.finish();

    assert!(
        !scratch.path().join("provider-ran").exists(),
        "a foreign peer's request launched a provider"
    );
    assert_eq!(
        queued(&endpoint),
        request.len(),
        "the watchdog read request bytes before proving its peer"
    );
    assert_eq!(output.status.code(), Some(REFUSED), "{output:?}");
}

#[test]
fn watchdog_rejects_oversized_frame_before_allocation() {
    for (case, length) in [("ceiling + 1", FRAME_LIMIT + 1), ("u64::MAX", u64::MAX)] {
        let (mut owner, endpoint) = UnixStream::pair().expect("watchdog channel");
        let child = direct(&endpoint);
        owner
            .write_all(&length.to_be_bytes())
            .expect("send the header");
        owner.write_all(&TRAILER).expect("queue trailing bytes");
        owner.shutdown(Shutdown::Write).expect("end the request");
        let output = child.finish();
        assert_eq!(
            queued(&endpoint),
            TRAILER.len(),
            "{case}: the watchdog read body bytes past an oversized header"
        );
        assert_eq!(
            output.status.code(),
            Some(REFUSED),
            "{case}: an oversized header must be refused with the fixed status: {output:?}"
        );
        assert!(output.stderr.is_empty(), "{case}: a refusal writes no text");
    }

    // Regression guard: the ceiling is inclusive, so a header at exactly 16 MiB is admitted and
    // its body is read.
    let (mut owner, endpoint) = UnixStream::pair().expect("watchdog channel");
    let child = direct(&endpoint);
    owner
        .write_all(&FRAME_LIMIT.to_be_bytes())
        .expect("send the header");
    owner.write_all(&TRAILER).expect("queue body bytes");
    owner.shutdown(Shutdown::Write).expect("end the request");
    let output = child.finish();
    assert_eq!(
        queued(&endpoint),
        0,
        "a header at the ceiling is admitted: {output:?}"
    );
}
