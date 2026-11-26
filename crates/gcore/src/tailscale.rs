//! This node's Tailscale MagicDNS name, read for the `/mcp` admitted hosts.
//!
//! A port of `node_dns_name` in src/gobby/ui_exposure.py (218-220) with the
//! `_read_node_info` checks (464 onward) and the `_run_json` command read
//! (534 onward). The command path is injected, so no test runs the real
//! `tailscale`. The child inherits this process's environment, as Python's
//! call passes no `env=`. On Unix every descriptor beyond stdio is marked
//! close-on-exec in the child, as Python's default `close_fds=True` closes
//! them. Where `close_range` serves, that covers every descriptor. Elsewhere
//! the descriptors are listed from /dev/fd before fork, so one another thread
//! opens without close-on-exec between that listing and the fork can still
//! reach the child; std opens every descriptor close-on-exec, so only a raw
//! open can. Every failure answers none and
//! logs one warning, as `_admitted_mcp_hosts` in src/gobby/servers/app_factory.py
//! does; no failure panics.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

/// Starts one job that reads a child pipe; production runs it on a new thread.
type SpawnReader<'a> = &'a dyn Fn(Box<dyn FnOnce() + Send>) -> io::Result<()>;

fn spawn_reader_thread(job: Box<dyn FnOnce() + Send>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("tailscale-read".to_string())
        .spawn(job)
        .map(drop)
}

/// The deadline of `tailscale status --json`, Python's `_READ_TIMEOUT_SECONDS`.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the deadline loop polls the child for its exit.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Runs `<command> status --json` under `timeout` and returns `Self.DNSName`
/// without its trailing dots, or none with a warning on any failure.
pub fn node_name(command: &Path, timeout: Duration) -> Option<String> {
    match read_node_name(command, timeout, &spawn_reader_thread) {
        Ok(name) => Some(name),
        Err(reason) => {
            log::warn!(
                "/mcp exposure host not admitted; Tailscale node name unavailable: {reason}"
            );
            None
        }
    }
}

/// `_read_node_info`: every check answers Python's `UiExposeError` text.
fn read_node_name(
    command: &Path,
    timeout: Duration,
    spawn_reader: SpawnReader<'_>,
) -> Result<String, String> {
    let status = run_json(command, &["status", "--json"], timeout, spawn_reader)?;
    if status.get("BackendState").and_then(Value::as_str) != Some("Running") {
        return Err("Tailscale backend is not running".to_string());
    }

    let tailnet = required_mapping(status.get("CurrentTailnet"), "CurrentTailnet")?;
    match tailnet.get("MagicDNSEnabled") {
        None | Some(Value::Null) | Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return Err("Tailscale MagicDNS is disabled".to_string()),
        Some(_) => return Err("Tailscale MagicDNS state is malformed".to_string()),
    }

    let self_status = required_mapping(status.get("Self"), "Self")?;
    match self_status.get("DNSName").and_then(Value::as_str) {
        Some(name) if !name.trim_matches('.').is_empty() => {
            Ok(name.trim_end_matches('.').to_string())
        }
        _ => Err("Tailscale status is missing this node's MagicDNS name".to_string()),
    }
}

fn required_mapping<'a>(
    value: Option<&'a Value>,
    label: &str,
) -> Result<&'a Map<String, Value>, String> {
    value
        .and_then(Value::as_object)
        .ok_or_else(|| format!("Tailscale {label} state is malformed"))
}

/// `_run_json`: runs the command with captured output under one deadline that
/// covers both its exit and the end of its output, as `subprocess.run` does.
fn run_json(
    command: &Path,
    arguments: &[&str],
    timeout: Duration,
    spawn_reader: SpawnReader<'_>,
) -> Result<Map<String, Value>, String> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| "tailscale command timeout is out of range".to_string())?;
    // No env is set, so the child inherits this process's environment, as
    // Python's call passes no `env=`.
    let mut command = Command::new(command);
    command
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    stdio_only::apply(&mut command)
        .map_err(|error| format!("tailscale command failed: {error}"))?;
    let mut child = command.spawn().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => "tailscale executable was not found".to_string(),
        _ => format!("tailscale command failed: {error}"),
    })?;
    // Both pipes drain while the child runs, so a large status cannot block it.
    let (stdout, stderr) = match drain(child.stdout.take(), spawn_reader)
        .and_then(|stdout| Ok((stdout, drain(child.stderr.take(), spawn_reader)?)))
    {
        Ok(readers) => readers,
        Err(error) => {
            // Killing the child closes its pipes, so a reader already started ends.
            kill(&mut child);
            return Err(format!(
                "tailscale command failed: cannot start an output reader: {error}"
            ));
        }
    };

    let exit = wait_until(&mut child, deadline)?;
    let stdout = collect(&stdout, deadline)?;
    let stderr = collect(&stderr, deadline)?;

    if !exit.success() {
        let detail = [&stderr, &stdout]
            .into_iter()
            .map(|stream| text_detail(stream))
            .find(|detail| !detail.is_empty())
            .unwrap_or_else(|| "unknown error".to_string());
        return Err(format!("tailscale command failed: {detail}"));
    }
    let text = std::str::from_utf8(&stdout)
        .map_err(|_| "tailscale returned malformed JSON".to_string())?;
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(payload)) => Ok(payload),
        _ => Err("tailscale returned malformed JSON".to_string()),
    }
}

/// Reads one child pipe to its end on a job `spawn_reader` starts.
fn drain(
    pipe: Option<impl Read + Send + 'static>,
    spawn_reader: SpawnReader<'_>,
) -> io::Result<Receiver<io::Result<Vec<u8>>>> {
    let (sender, receiver) = mpsc::channel();
    match pipe {
        Some(mut pipe) => {
            spawn_reader(Box::new(move || {
                let mut bytes = Vec::new();
                let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
                // The receiver is gone only after a deadline already answered.
                let _ = sender.send(result);
            }))?;
        }
        None => {
            let _ = sender.send(Ok(Vec::new()));
        }
    }
    Ok(receiver)
}

/// Leaves the child only stdio: every other descriptor closes at its exec.
#[cfg(unix)]
mod stdio_only {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    pub(super) fn apply(command: &mut Command) -> io::Result<()> {
        let seal = Seal::choose()?;
        // SAFETY: the closure runs only in the fork child before exec. It reads
        // captured state, allocates nothing, and calls only async-signal-safe
        // descriptor operations.
        unsafe {
            command.pre_exec(move || seal.run());
        }
        Ok(())
    }

    /// How the fork child marks its descriptors, chosen before fork.
    enum Seal {
        /// One `close_range` call over 3 and up, which this process has just
        /// made successfully on a descriptor of its own. Should the child's call
        /// still fail, the spawn fails, so no descriptor is left unmarked.
        #[cfg(target_os = "linux")]
        Range,
        /// The descriptors listed from /dev/fd, each marked in turn.
        Listed(Vec<i32>),
    }

    impl Seal {
        /// `close_range` when this process can make the call, which needs no
        /// listing. On any error of that call, or where it does not exist, the
        /// listing.
        fn choose() -> io::Result<Self> {
            #[cfg(target_os = "linux")]
            {
                if close_range_serves() {
                    return Ok(Self::Range);
                }
            }
            Ok(Self::Listed(open_descriptors()?))
        }

        fn run(&self) -> io::Result<()> {
            match self {
                #[cfg(target_os = "linux")]
                Self::Range => close_range_cloexec(3, u32::MAX),
                Self::Listed(open) => mark_listed(open),
            }
        }
    }

    /// Marks `first..=last` close-on-exec with one `close_range` call.
    #[cfg(target_os = "linux")]
    fn close_range_cloexec(first: u32, last: u32) -> io::Result<()> {
        // SAFETY: this syscall changes only descriptor flags in the range given.
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first,
                last,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Whether `close_range` with close-on-exec succeeds here. The probe runs on
    /// a descriptor std opened close-on-exec, so success changes nothing; a
    /// kernel without the call or the flag, or a filter that refuses it, answers
    /// false.
    #[cfg(target_os = "linux")]
    fn close_range_serves() -> bool {
        use std::os::fd::AsRawFd;

        let Ok(probe) = std::fs::File::open("/dev/null") else {
            return false;
        };
        let Ok(fd) = u32::try_from(probe.as_raw_fd()) else {
            return false;
        };
        close_range_cloexec(fd, fd).is_ok()
    }

    /// This process's open descriptors from 3 up, listed before fork because a
    /// directory read allocates. Walking only these, not every number below the
    /// descriptor limit, keeps the spawn fast under a limit of a million or more.
    /// A descriptor another thread opens without close-on-exec between this
    /// listing and the fork is not in the list.
    fn open_descriptors() -> io::Result<Vec<i32>> {
        let mut open = Vec::new();
        for entry in std::fs::read_dir("/dev/fd")? {
            if let Some(fd) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
                .filter(|fd| *fd > 2)
            {
                open.push(fd);
            }
        }
        Ok(open)
    }

    /// Marks each listed descriptor close-on-exec. Marking, not closing, keeps
    /// std's exec-status pipe open until exec reports its outcome.
    fn mark_listed(open: &[i32]) -> io::Result<()> {
        for &fd in open {
            // SAFETY: fcntl is async-signal-safe and checks each integer descriptor.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags < 0 {
                let error = io::Error::last_os_error();
                // The listing's own directory descriptor is closed by now.
                if error.raw_os_error() == Some(libc::EBADF) {
                    continue;
                }
                return Err(error);
            }
            if flags & libc::FD_CLOEXEC != 0 {
                continue;
            }
            // SAFETY: the descriptor is open in this fork child; its flags are kept
            // and close-on-exec is added.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

/// Waits for the child until `deadline`, killing it once the deadline passes.
fn wait_until(child: &mut Child, deadline: Instant) -> Result<ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill(child);
                    return Err("tailscale command timed out".to_string());
                }
                std::thread::sleep(POLL_INTERVAL.min(deadline - now));
            }
            Err(error) => {
                kill(child);
                return Err(format!("tailscale command failed: {error}"));
            }
        }
    }
}

fn kill(child: &mut Child) {
    // The child may already have exited; either way it is reaped here.
    let _ = child.kill();
    let _ = child.wait();
}

/// One pipe's bytes, or the deadline's answer when a process that outlived the
/// child still holds the pipe open.
fn collect(stream: &Receiver<io::Result<Vec<u8>>>, deadline: Instant) -> Result<Vec<u8>, String> {
    match stream.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(format!("tailscale command failed: {error}")),
        Err(RecvTimeoutError::Timeout) => Err("tailscale command timed out".to_string()),
        Err(RecvTimeoutError::Disconnected) => {
            Err("tailscale command failed: output pipe closed unread".to_string())
        }
    }
}

/// A failure detail as Python's `text=True` read and `str.strip()` give it:
/// universal newlines, then Python's whitespace set (Rust's plus U+001C..U+001F).
fn text_detail(stream: &[u8]) -> String {
    String::from_utf8_lossy(stream)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::{READ_TIMEOUT, node_name, read_node_name, spawn_reader_thread};
    use crate::test_log::{Captured, Rendezvous};
    use std::cell::Cell;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const TARGET: &str = "gobby_core::tailscale";
    const WARN_PREFIX: &str =
        "WARN: /mcp exposure host not admitted; Tailscale node name unavailable: ";
    const FIXTURE_TIMEOUT: Duration = Duration::from_secs(10);
    /// Longer than a read's own deadline, so only a partner that never arrives
    /// runs a meeting out.
    const MEETING_TIMEOUT: Duration = Duration::from_secs(30);

    /// Runs `f` and returns what this module logged on this thread while it
    /// ran, as `LEVEL: message`.
    fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
        let (result, records) = crate::test_log::capture(f);
        let lines = records
            .iter()
            .filter(|record| record.target == TARGET)
            .map(Captured::line)
            .collect();
        (result, lines)
    }

    fn warning(reason: &str) -> Vec<String> {
        vec![format!("{WARN_PREFIX}{reason}")]
    }

    /// A read that answered `name` and logged nothing.
    fn found(name: &str) -> (Option<String>, Vec<String>) {
        (Some(name.to_string()), Vec::new())
    }

    /// A fake `tailscale` that answers only `status --json`, writing `stdout`
    /// and `stderr` and exiting with `code`.
    struct FakeTailscale {
        dir: tempfile::TempDir,
    }

    impl FakeTailscale {
        fn new(stdout: &[u8], stderr: &str, code: i32) -> Self {
            let dir = tempfile::tempdir().expect("fixture dir");
            std::fs::write(dir.path().join("stdout"), stdout).expect("fixture stdout");
            std::fs::write(dir.path().join("stderr"), stderr).expect("fixture stderr");
            let body = format!(
                "if [ \"$#\" -ne 2 ] || [ \"$1\" != status ] || [ \"$2\" != --json ]; then\n\
                 \x20 echo \"unexpected argv: $*\" >&2\n\
                 \x20 exit 64\n\
                 fi\n\
                 cat \"{dir}/stdout\"\n\
                 cat \"{dir}/stderr\" >&2\n\
                 exit {code}\n",
                dir = dir.path().display(),
            );
            write_script(dir.path(), &body);
            Self { dir }
        }

        fn answering(status: &serde_json::Value) -> Self {
            Self::new(status.to_string().as_bytes(), "", 0)
        }

        /// A fake whose whole body is `body`, run by /bin/sh.
        fn script(body: &str) -> Self {
            let dir = tempfile::tempdir().expect("fixture dir");
            write_script(dir.path(), body);
            Self { dir }
        }

        fn command(&self) -> PathBuf {
            self.dir.path().join("tailscale")
        }
    }

    fn write_script(dir: &Path, body: &str) {
        let path = dir.join("tailscale");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("fixture script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("fixture script mode");
    }

    fn running(dns_name: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "BackendState": "Running",
            "CurrentTailnet": {"MagicDNSEnabled": true},
            "Self": {"DNSName": dns_name},
        })
    }

    fn read(fake: &FakeTailscale) -> (Option<String>, Vec<String>) {
        capture_logs(|| node_name(&fake.command(), FIXTURE_TIMEOUT))
    }

    #[test]
    fn node_name_strips_the_trailing_dot_of_self_dns_name() {
        let fake = FakeTailscale::answering(&running("node-a.tailnet-fixture.ts.net.".into()));

        assert_eq!(read(&fake), found("node-a.tailnet-fixture.ts.net"));
    }

    #[test]
    fn node_name_keeps_a_name_without_a_trailing_dot_and_strips_every_trailing_dot() {
        let plain = FakeTailscale::answering(&running("node-b.tailnet-fixture.ts.net".into()));
        let dotted = FakeTailscale::answering(&running("node-c.tailnet-fixture.ts.net..".into()));

        assert_eq!(
            (read(&plain), read(&dotted)),
            (
                found("node-b.tailnet-fixture.ts.net"),
                found("node-c.tailnet-fixture.ts.net"),
            )
        );
    }

    #[test]
    fn node_name_accepts_an_absent_or_null_magic_dns_flag() {
        let absent = FakeTailscale::answering(&serde_json::json!({
            "BackendState": "Running",
            "CurrentTailnet": {},
            "Self": {"DNSName": "node-d.tailnet-fixture.ts.net."},
        }));
        let null = FakeTailscale::answering(&serde_json::json!({
            "BackendState": "Running",
            "CurrentTailnet": {"MagicDNSEnabled": null},
            "Self": {"DNSName": "node-e.tailnet-fixture.ts.net."},
        }));

        assert_eq!(
            (read(&absent), read(&null)),
            (
                found("node-d.tailnet-fixture.ts.net"),
                found("node-e.tailnet-fixture.ts.net"),
            )
        );
    }

    #[test]
    fn node_name_drains_a_status_larger_than_a_pipe_buffer() {
        let mut status = running("node-f.tailnet-fixture.ts.net.".into());
        status["Peer"] = serde_json::json!({"fixture-peer": "p".repeat(256 * 1024)});
        let fake = FakeTailscale::answering(&status);

        assert_eq!(read(&fake), found("node-f.tailnet-fixture.ts.net"));
    }

    #[test]
    fn node_name_child_inherits_this_process_environment() {
        let home = std::env::var("HOME").expect("HOME is set for the test process");
        let fake = FakeTailscale::script(
            "printf '{\"BackendState\":\"Running\",\"CurrentTailnet\":{},\
             \"Self\":{\"DNSName\":\"inherited-%s.\"}}' \"$HOME\"\n",
        );

        assert_eq!(read(&fake), (Some(format!("inherited-{home}")), Vec::new()));
    }

    #[test]
    fn node_name_child_inherits_no_descriptor_beyond_stdio() {
        // SAFETY: dup takes and returns plain integers; std opens every descriptor
        // close-on-exec, so only a raw dup leaves one the child could inherit.
        let raw = unsafe { libc::dup(2) };
        assert!(raw > 2, "dup failed: {}", std::io::Error::last_os_error());
        // SAFETY: `raw` was just returned by dup and nothing else owns it.
        let leaked = unsafe { OwnedFd::from_raw_fd(raw) };
        let fake = FakeTailscale::script(&format!(
            "state() {{ if [ -e \"/dev/fd/$1\" ]; then echo open; else echo closed; fi; }}\n\
             printf '{{\"BackendState\":\"Running\",\"CurrentTailnet\":{{}},\
             \"Self\":{{\"DNSName\":\"stdio-%s-other-%s.\"}}}}' \"$(state 2)\" \"$(state {fd})\"\n",
            fd = leaked.as_raw_fd(),
        ));

        let observed = read(&fake);
        drop(leaked);
        assert_eq!(observed, found("stdio-open-other-closed"));
    }

    #[test]
    fn node_name_is_none_with_a_warning_when_the_timeout_overflows_the_clock() {
        let dir = tempfile::tempdir().expect("fixture dir");
        let marker = dir.path().join("ran");
        let fake = FakeTailscale::script(&format!(
            ": > \"{marker}\"\nprintf '{{}}'\n",
            marker = marker.display(),
        ));

        let observed = capture_logs(|| node_name(&fake.command(), Duration::MAX));
        assert_eq!(
            (observed, marker.exists()),
            (
                (None, warning("tailscale command timeout is out of range")),
                false
            )
        );
    }

    /// A fake that records its pid in `pid` and then sleeps as that same process.
    fn sleeper_reporting_its_pid() -> (FakeTailscale, PathBuf) {
        let dir = tempfile::tempdir().expect("fixture dir");
        let pid = dir.path().join("pid");
        write_script(
            dir.path(),
            &format!(
                "echo $$ > \"{pid}.partial\" && mv \"{pid}.partial\" \"{pid}\"\nexec sleep 30\n",
                pid = pid.display(),
            ),
        );
        (FakeTailscale { dir }, pid)
    }

    /// The pid the fake recorded, waiting for it up to the fixture timeout.
    fn reported_pid(path: &Path) -> libc::pid_t {
        let deadline = Instant::now() + FIXTURE_TIMEOUT;
        loop {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "the fake never reported its pid");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether `pid` names a process, a zombie included; a live one is killed.
    fn still_running(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks that the pid exists.
        let exists = unsafe { libc::kill(pid, 0) } == 0;
        if exists {
            // SAFETY: the pid is the fixture's own sleeper, left by a failed read.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        exists
    }

    #[test]
    fn node_name_read_fails_and_ends_the_child_when_an_output_reader_cannot_start() {
        let (first_fake, first_pid) = sleeper_reporting_its_pid();
        let (second_fake, second_pid) = sleeper_reporting_its_pid();
        // A refusal waits for the child's pid, so the child has started when the
        // read ends it.
        let refuse = |pid: &Path| {
            reported_pid(pid);
            Err(std::io::Error::other("fixture reader refused"))
        };
        let refuse_first =
            |_: Box<dyn FnOnce() + Send>| -> std::io::Result<()> { refuse(&first_pid) };
        let calls = Cell::new(0);
        let refuse_second = |job: Box<dyn FnOnce() + Send>| -> std::io::Result<()> {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                spawn_reader_thread(job)
            } else {
                refuse(&second_pid)
            }
        };
        let started = Instant::now();

        let observed = [
            read_node_name(&first_fake.command(), FIXTURE_TIMEOUT, &refuse_first),
            read_node_name(&second_fake.command(), FIXTURE_TIMEOUT, &refuse_second),
        ];
        let elapsed = started.elapsed();
        let running = [
            still_running(reported_pid(&first_pid)),
            still_running(reported_pid(&second_pid)),
        ];

        let expected =
            "tailscale command failed: cannot start an output reader: fixture reader refused";
        assert_eq!(
            (
                observed,
                calls.get(),
                running,
                elapsed < Duration::from_secs(5)
            ),
            (
                [Err(expected.to_string()), Err(expected.to_string())],
                2,
                [false, false],
                true
            ),
            "elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn node_name_is_none_with_a_warning_for_each_malformed_status() {
        let cases: Vec<(serde_json::Value, &str)> = vec![
            (
                serde_json::json!({"CurrentTailnet": {}, "Self": {"DNSName": "n."}}),
                "Tailscale backend is not running",
            ),
            (
                serde_json::json!({
                    "BackendState": "NeedsLogin",
                    "CurrentTailnet": {},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale backend is not running",
            ),
            (
                serde_json::json!({"BackendState": "Running", "Self": {"DNSName": "n."}}),
                "Tailscale CurrentTailnet state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": null,
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale CurrentTailnet state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": ["fixture"],
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale CurrentTailnet state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {"MagicDNSEnabled": false},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale MagicDNS is disabled",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {"MagicDNSEnabled": 1},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale MagicDNS state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {"MagicDNSEnabled": "yes"},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale MagicDNS state is malformed",
            ),
            (
                serde_json::json!({"BackendState": "Running", "CurrentTailnet": {}}),
                "Tailscale Self state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {},
                    "Self": "node-g.tailnet-fixture.ts.net.",
                }),
                "Tailscale Self state is malformed",
            ),
            (
                serde_json::json!({"BackendState": "Running", "CurrentTailnet": {}, "Self": {}}),
                "Tailscale status is missing this node's MagicDNS name",
            ),
            (
                running(serde_json::json!(7)),
                "Tailscale status is missing this node's MagicDNS name",
            ),
            (
                running("".into()),
                "Tailscale status is missing this node's MagicDNS name",
            ),
            (
                running(".".into()),
                "Tailscale status is missing this node's MagicDNS name",
            ),
        ];

        let observed: Vec<_> = cases
            .iter()
            .map(|(status, _)| read(&FakeTailscale::answering(status)))
            .collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|(_, reason)| (None, warning(reason)))
            .collect();
        assert_eq!(observed, expected);
    }

    #[test]
    fn node_name_is_none_with_a_warning_for_each_command_failure() {
        let valid = running("node-h.tailnet-fixture.ts.net.".into()).to_string();
        let cases: Vec<(FakeTailscale, String)> = vec![
            (
                FakeTailscale::new(b"", "not logged in\n", 1),
                "tailscale command failed: not logged in".to_string(),
            ),
            (
                FakeTailscale::new(b"  fixture stdout detail \n", "", 2),
                "tailscale command failed: fixture stdout detail".to_string(),
            ),
            (
                FakeTailscale::new(b"", "", 3),
                "tailscale command failed: unknown error".to_string(),
            ),
            (
                FakeTailscale::new(valid.as_bytes(), "", 1),
                format!("tailscale command failed: {valid}"),
            ),
            (
                FakeTailscale::new(b"not json", "", 0),
                "tailscale returned malformed JSON".to_string(),
            ),
            (
                FakeTailscale::new(b"[]", "", 0),
                "tailscale returned malformed JSON".to_string(),
            ),
            (
                FakeTailscale::new(b"\xff\xfe", "", 0),
                "tailscale returned malformed JSON".to_string(),
            ),
        ];

        let observed: Vec<_> = cases.iter().map(|(fake, _)| read(fake)).collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|(_, reason)| (None, warning(reason)))
            .collect();
        assert_eq!(observed, expected);
    }

    #[test]
    fn node_name_warnings_are_captured_per_thread_while_reads_overlap() {
        let not_running = FakeTailscale::answering(&serde_json::json!({
            "CurrentTailnet": {},
            "Self": {"DNSName": "n."},
        }));
        let disabled = FakeTailscale::answering(&serde_json::json!({
            "BackendState": "Running",
            "CurrentTailnet": {"MagicDNSEnabled": false},
            "Self": {"DNSName": "n."},
        }));
        // Both reads start inside their captures together and both finish
        // logging before either capture ends. A read that panics leaves its
        // partner's wait to time out and fail, not hang.
        let inside = Rendezvous::new(2, MEETING_TIMEOUT);
        let overlapped = |fake: &FakeTailscale| {
            capture_logs(|| {
                inside.wait();
                let name = node_name(&fake.command(), FIXTURE_TIMEOUT);
                inside.wait();
                name
            })
        };

        let observed = std::thread::scope(|scope| {
            let first = scope.spawn(|| overlapped(&not_running));
            let second = scope.spawn(|| overlapped(&disabled));
            [
                first.join().expect("first read thread"),
                second.join().expect("second read thread"),
            ]
        });
        assert_eq!(
            observed,
            [
                (None, warning("Tailscale backend is not running")),
                (None, warning("Tailscale MagicDNS is disabled")),
            ]
        );
    }

    #[test]
    fn node_name_is_none_with_a_warning_when_the_executable_is_missing() {
        let dir = tempfile::tempdir().expect("fixture dir");
        let missing = dir.path().join("tailscale");

        assert_eq!(
            capture_logs(|| node_name(&missing, FIXTURE_TIMEOUT)),
            (None, warning("tailscale executable was not found"))
        );
    }

    #[test]
    fn node_name_is_none_with_a_warning_when_the_command_cannot_start() {
        let fake = FakeTailscale::answering(&running("node-i.tailnet-fixture.ts.net.".into()));
        std::fs::set_permissions(fake.command(), std::fs::Permissions::from_mode(0o644))
            .expect("fixture script mode");

        let (result, warnings) = read(&fake);
        let prefix = format!("{WARN_PREFIX}tailscale command failed: ");
        assert_eq!(
            (
                result,
                warnings.len(),
                warnings.first().map(|line| line.starts_with(&prefix))
            ),
            (None, 1, Some(true)),
            "warnings: {warnings:?}"
        );
    }

    #[test]
    fn node_name_stops_at_its_deadline_with_a_warning() {
        // `exec` makes the sleeping process the child itself, so a kill leaves no
        // grandchild holding the output pipe open.
        let fake = FakeTailscale::script("exec sleep 30\n");
        let started = Instant::now();

        let observed = capture_logs(|| node_name(&fake.command(), Duration::from_millis(200)));
        let elapsed = started.elapsed();

        assert_eq!(
            (observed, elapsed < Duration::from_secs(5), READ_TIMEOUT),
            (
                (None, warning("tailscale command timed out")),
                true,
                Duration::from_secs(5)
            ),
            "elapsed: {elapsed:?}"
        );
    }
}
