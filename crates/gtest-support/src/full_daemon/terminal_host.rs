//! The detached gterm host that gdaemon starts, which outlives its daemon by design. The harness
//! builds it when missing, installs it into the run home, and stops it at teardown. This module
//! also finds the run's processes (the worker, the host, anything left in the run's root) from one
//! process-table read, and stops the strays that outlive the orderly teardown.

use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::Instant;

use super::POLL;
#[cfg(unix)]
use super::process::NAME_COLUMN;
use super::process::{Identity, pid_alive, signal_pid};
use super::{FullDaemonError, WORKER_GRACE};

/// The gterm binary file name for this platform (`gterm` or `gterm.exe`).
fn gterm_file_name() -> String {
    format!("gterm{}", std::env::consts::EXE_SUFFIX)
}

/// The gterm binary next to gdaemon. Built with the same profile when it is missing.
pub fn ensure_gterm(gdaemon: &Path, repo_root: &Path) -> Result<PathBuf, FullDaemonError> {
    let built = gdaemon.with_file_name(gterm_file_name());
    if built.is_file() {
        return Ok(built);
    }
    let target = gdaemon.parent().and_then(Path::parent).ok_or_else(|| {
        FullDaemonError::Missing(format!("no target directory above {}", gdaemon.display()))
    })?;
    // gdaemon's profile directory names the build profile, so gterm is built in the same one.
    let release = gdaemon
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "release");
    let mut args = vec![
        "build",
        "-p",
        "gobby-terminal",
        "--features",
        "vt-engine",
        "--bin",
        "gterm",
    ];
    if release {
        args.push("--release");
    }
    let output = Command::new("cargo")
        .args(&args)
        .env("CARGO_TARGET_DIR", target)
        .current_dir(repo_root)
        .output()
        .map_err(|error| FullDaemonError::Io(format!("run cargo for gterm: {error}")))?;
    if !output.status.success() {
        return Err(FullDaemonError::Missing(format!(
            "cargo could not build gterm:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    if built.is_file() {
        Ok(built)
    } else {
        Err(FullDaemonError::Missing(format!(
            "gterm is absent at {}",
            built.display()
        )))
    }
}

/// Copies gterm into `<home>/bin`, where the daemon launches it from, executable on Unix.
pub fn install_gterm(gterm: &Path, home: &Path) -> Result<(), FullDaemonError> {
    let bin = home.join("bin");
    fs::create_dir_all(&bin)
        .map_err(|error| FullDaemonError::Io(format!("create the home bin directory: {error}")))?;
    let target = bin.join(gterm_file_name());
    fs::copy(gterm, &target)
        .map_err(|error| FullDaemonError::Io(format!("copy gterm into the home: {error}")))?;
    #[cfg(unix)]
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
        .map_err(|error| FullDaemonError::Io(format!("chmod gterm: {error}")))?;
    Ok(())
}

/// Whether the process is a gterm host, by its short process name (`gterm` or `gterm-<hash>`).
/// The pinned image is named `gterm-<sha256>`, and the `ps` column truncates it to 16 characters.
/// Windows has no name column in plain std, so the name check reports false there: the host is
/// then not stopped by the harness (a found line for the Windows smoke test).
#[cfg(unix)]
pub(super) fn is_gterm_host(pid: u32) -> bool {
    Command::new("ps")
        .args(["-o", &format!("{NAME_COLUMN}="), "-p", &pid.to_string()])
        .output()
        .map(|output| {
            let name = String::from_utf8_lossy(&output.stdout);
            let name = name.trim();
            name == "gterm" || name.starts_with("gterm-")
        })
        .unwrap_or(false)
}

#[cfg(windows)]
pub(super) fn is_gterm_host(_pid: u32) -> bool {
    false
}

/// One row of the process table, read in a single `ps` call.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct ProcessRow {
    pid: u32,
    ppid: u32,
    pgid: u32,
    zombie: bool,
}

#[cfg(unix)]
fn process_table() -> Vec<ProcessRow> {
    let Ok(output) = Command::new("ps")
        .args([
            "-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "stat=",
        ])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(ProcessRow {
                pid: fields.next()?.parse().ok()?,
                ppid: fields.next()?.parse().ok()?,
                pgid: fields.next()?.parse().ok()?,
                zombie: fields.next()?.starts_with('Z'),
            })
        })
        .collect()
}

/// The gterm hosts that are children of `parent` (gdaemon), live ones only. Unix reads the
/// process table; Windows has no name check in plain std, so it finds none.
#[cfg(unix)]
pub fn terminal_host_children(parent: u32) -> Vec<u32> {
    if parent == 0 {
        return Vec::new();
    }
    process_table()
        .into_iter()
        .filter(|row| row.ppid == parent && !row.zombie && is_gterm_host(row.pid))
        .map(|row| row.pid)
        .collect()
}

#[cfg(windows)]
pub fn terminal_host_children(_parent: u32) -> Vec<u32> {
    Vec::new()
}

/// The host pid from the `gterm.pid` file in its socket directory.
pub fn read_host_pid(socket_dir: &Path) -> Option<u32> {
    if socket_dir.as_os_str().is_empty() {
        return None;
    }
    fs::read_to_string(socket_dir.join("gterm.pid"))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

/// The pids that are live gterm hosts, each with the start time that identifies it. A pid that is
/// gone, or that a process with another name holds, is dropped.
pub fn live_terminal_hosts(pids: &[u32]) -> Vec<Identity> {
    pids.iter()
        .copied()
        .filter(|&pid| pid_alive(pid) && is_gterm_host(pid))
        .filter_map(Identity::observe)
        .collect()
}

/// Whether the identified host is still that live gterm process.
pub fn host_is_live(host: &Identity) -> bool {
    host.is_same_process() && pid_alive(host.pid) && is_gterm_host(host.pid)
}

/// Stops a live gterm host: SIGTERM, then the forced stop after the grace period. Each signal goes
/// out only while the pid still names the identified host. Returns whether a live host was
/// actually signalled, which decides whether the teardown step is recorded.
pub fn stop_terminal_host(host: &Identity) -> bool {
    if !host_is_live(host) {
        return false;
    }
    signal_pid(host.pid, true);
    let deadline = Instant::now() + WORKER_GRACE;
    while host_is_live(host) && Instant::now() < deadline {
        sleep(POLL);
    }
    if host_is_live(host) {
        signal_pid(host.pid, false);
    }
    true
}

/// Stops the shared sandbox monitor among a run's remaining processes: SIGTERM, then a wait of up
/// to the grace period. gdaemon starts it in its own session to outlive the daemon, and it ends
/// only once it has been idle for 30 seconds. On the signal it ends its log reader before it
/// exits. `pids` keeps every process that still runs then, a monitor that stayed included.
pub(super) fn stop_sandbox_monitors(pids: &mut Vec<u32>) {
    let monitors: Vec<Identity> = pids
        .iter()
        .copied()
        .filter(|&pid| is_sandbox_monitor(pid))
        .filter_map(Identity::observe)
        .collect();
    if monitors.is_empty() {
        return;
    }
    for monitor in &monitors {
        signal_pid(monitor.pid, true);
    }
    let deadline = Instant::now() + WORKER_GRACE;
    while monitors
        .iter()
        .any(|monitor| pid_alive(monitor.pid) && monitor.is_same_process())
        && Instant::now() < deadline
    {
        sleep(POLL);
    }
    pids.retain(|&pid| pid_alive(pid));
}

/// Whether the process was started as a sandbox monitor, by the arguments every one is given.
#[cfg(unix)]
fn is_sandbox_monitor(pid: u32) -> bool {
    Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .map(|output| {
            let line = String::from_utf8_lossy(&output.stdout);
            line.contains(" --monitor ") && line.trim_end().ends_with("/logs/sandbox-violations")
        })
        .unwrap_or(false)
}

#[cfg(windows)]
fn is_sandbox_monitor(_pid: u32) -> bool {
    false
}

/// The live members of the given process groups, each identified by pid and start time. Taken
/// while the group leaders still run, so a pid reused after a leader exits is never among them.
pub(super) fn group_snapshot(groups: &[u32]) -> Vec<Identity> {
    group_members(groups)
        .into_iter()
        .filter_map(Identity::observe)
        .collect()
}

/// The live processes of a run: those whose cwd is under `root` or whose process group is one of
/// `groups`. Zombies are not live, and the calling process is never reported.
pub fn processes_in_run(root: &Path, groups: &[u32]) -> Vec<u32> {
    let own = std::process::id();
    let mut found: BTreeSet<u32> = cwd_pids(root).into_iter().collect();
    found.extend(group_members(groups));
    found
        .into_iter()
        .filter(|&pid| pid > 1 && pid != own && pid_alive(pid))
        .collect()
}

/// The live members of the given process groups. Group 0 and 1 name no run group.
#[cfg(unix)]
fn group_members(groups: &[u32]) -> Vec<u32> {
    let groups: Vec<u32> = groups.iter().copied().filter(|&group| group > 1).collect();
    if groups.is_empty() {
        return Vec::new();
    }
    process_table()
        .into_iter()
        .filter(|row| !row.zombie && groups.contains(&row.pgid))
        .map(|row| row.pid)
        .collect()
}

#[cfg(windows)]
fn group_members(_groups: &[u32]) -> Vec<u32> {
    Vec::new()
}

/// The pids whose current directory is under `root`. Linux reads /proc; elsewhere lsof answers.
#[cfg(target_os = "linux")]
fn cwd_pids(root: &Path) -> Vec<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let cwd = fs::read_link(entry.path().join("cwd")).ok()?;
            cwd.starts_with(root).then_some(pid)
        })
        .collect()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn cwd_pids(root: &Path) -> Vec<u32> {
    let Ok(output) = Command::new("lsof")
        .args(["-w", "-a", "-d", "cwd", "-Fpn"])
        .output()
    else {
        return Vec::new();
    };
    let mut pid = None;
    let mut found = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse::<u32>().ok();
        } else if let Some(path) = line.strip_prefix('n') {
            found.extend(pid.filter(|_| Path::new(path).starts_with(root)));
        }
    }
    found
}

#[cfg(windows)]
fn cwd_pids(_root: &Path) -> Vec<u32> {
    Vec::new()
}

/// Stops processes that outlived the run's orderly teardown: SIGTERM, the grace period, then
/// SIGKILL for any still alive. Each pid is identified before the first signal, and each signal
/// goes out only while the process is still that one, so a pid reused during the grace period is
/// left alone.
pub(super) fn stop_strays(pids: &[u32]) {
    let strays: Vec<Identity> = pids.iter().copied().filter_map(Identity::observe).collect();
    for stray in &strays {
        signal_pid(stray.pid, true);
    }
    let deadline = Instant::now() + WORKER_GRACE;
    while strays
        .iter()
        .any(|stray| pid_alive(stray.pid) && stray.is_same_process())
        && Instant::now() < deadline
    {
        sleep(POLL);
    }
    for stray in &strays {
        if pid_alive(stray.pid) && stray.is_same_process() {
            signal_pid(stray.pid, false);
        }
    }
}

/// The Python worker: a child of gdaemon that leads its own process group, and is not a gterm
/// host. The host also leads a group and is gdaemon's child, so the host is excluded by name.
#[cfg(unix)]
pub(super) fn worker_of(daemon_pid: u32) -> Option<u32> {
    if daemon_pid == 0 {
        return None;
    }
    process_table()
        .into_iter()
        .find(|row| {
            row.ppid == daemon_pid && row.pid == row.pgid && !row.zombie && !is_gterm_host(row.pid)
        })
        .map(|row| row.pid)
}

/// Plain std cannot read the process table on Windows, so no worker is found through its parent.
#[cfg(windows)]
pub(super) fn worker_of(_daemon_pid: u32) -> Option<u32> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    use super::super::FullDaemon;
    use super::*;

    /// A `sleep` the test started in its own process group, killed and reaped on drop.
    struct Owned(Child);

    impl Owned {
        fn spawn(program: &Path, dir: &Path) -> Self {
            let child = Command::new(program)
                .arg("600")
                .current_dir(dir)
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            Self(child)
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn teardown_leaves_a_recorded_pid_that_is_not_a_gterm_host() {
        let outside = tempfile::tempdir().expect("tempdir");
        let sleeper = Owned::spawn(Path::new("/bin/sleep"), outside.path());
        let host_dir = tempfile::tempdir().expect("tempdir");
        fs::write(host_dir.path().join("gterm.pid"), sleeper.pid().to_string())
            .expect("write gterm.pid");
        let root = tempfile::tempdir().expect("tempdir");
        let root_canonical = fs::canonicalize(root.path()).expect("canonical root");
        let daemon = FullDaemon {
            root: Some(root),
            host_dir: Some(host_dir),
            keep: false,
            database: None,
            database_name: None,
            child: None,
            daemon_pid: 0,
            worker: None,
            front_door: String::new(),
            operator_key: String::new(),
            ready_ceiling: Duration::from_secs(1),
            readiness_path: String::new(),
            ready_file: None,
            launch: None,
            watch: None,
            relays: None,
            root_canonical,
        };
        let result = daemon.teardown();
        assert!(
            result.is_ok(),
            "teardown must not signal a recorded pid that is not a gterm host: {result:?}"
        );
        assert!(
            pid_alive(sleeper.pid()),
            "the non-gterm process named by gterm.pid must survive teardown"
        );
    }

    /// A run with no home, no database and no gdaemon child, standing in for one whose gdaemon is
    /// `daemon_pid` and whose recorded worker is `worker`.
    fn bare_run(daemon_pid: u32, worker: Option<Identity>) -> FullDaemon {
        FullDaemon {
            root: None,
            host_dir: None,
            keep: false,
            database: None,
            database_name: None,
            child: None,
            daemon_pid,
            worker,
            front_door: String::new(),
            operator_key: String::new(),
            ready_ceiling: Duration::from_secs(1),
            readiness_path: String::new(),
            ready_file: None,
            launch: None,
            watch: None,
            relays: None,
            root_canonical: PathBuf::new(),
        }
    }

    /// A worker that died after it was recorded, and the process group leader that replaced it
    /// as a child of the stand-in gdaemon (this test process).
    fn replaced_worker(dir: &Path) -> (Identity, Owned) {
        let first = Owned::spawn(Path::new("/bin/sleep"), dir);
        let recorded = Identity::observe(first.pid()).expect("observe the first worker");
        drop(first);
        assert!(
            !recorded.is_same_process(),
            "the recorded worker is dead before the replacement starts"
        );
        (recorded, Owned::spawn(Path::new("/bin/sleep"), dir))
    }

    #[test]
    fn a_stop_reaches_the_worker_that_replaced_a_dead_recorded_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (recorded, replacement) = replaced_worker(dir.path());
        let mut run = bare_run(std::process::id(), Some(recorded));
        let taken = run.take_current_worker(true);
        assert_eq!(
            taken.map(|worker| worker.pid),
            Some(replacement.pid()),
            "while gdaemon runs, the stop names its current worker, not the dead recorded one"
        );
    }

    #[test]
    fn without_a_running_gdaemon_a_stop_names_only_a_live_recorded_worker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (dead, _replacement) = replaced_worker(dir.path());
        let mut gone = bare_run(std::process::id(), Some(dead));
        assert_eq!(
            gone.take_current_worker(false).map(|worker| worker.pid),
            None,
            "a dead recorded worker names nothing to stop"
        );
        let live = Owned::spawn(Path::new("/bin/sleep"), dir.path());
        let identity = Identity::observe(live.pid()).expect("observe the live worker");
        let mut kept = bare_run(std::process::id(), Some(identity));
        assert_eq!(
            kept.take_current_worker(false).map(|worker| worker.pid),
            Some(live.pid()),
            "a live recorded worker is the one to stop"
        );
    }

    #[test]
    fn live_terminal_hosts_drops_a_dead_pid_and_a_process_that_is_not_gterm() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plain = Owned::spawn(Path::new("/bin/sleep"), dir.path());
        let mut dead_child = Command::new("true").spawn().expect("spawn true");
        let dead = dead_child.id();
        dead_child.wait().expect("reap true");
        let kept = live_terminal_hosts(&[dead, plain.pid()]);
        assert!(
            kept.is_empty(),
            "neither pid is a live gterm host: {kept:?}"
        );
    }

    /// Set for the copy of this test binary that stands in for a gterm host.
    const STAND_IN: &str = "GOBBY_TEST_GTERM_STAND_IN";
    const STAND_IN_BODY: &str =
        "full_daemon::terminal_host::tests::a_gterm_stand_in_sleeps_when_asked";

    /// The body of the stand-in process, and a no-op in an ordinary run.
    #[test]
    fn a_gterm_stand_in_sleeps_when_asked() {
        // test-quality: allow NO_ASSERTION, SLEEP_IN_TEST -- not a test: the body of the stand-in process the host tests launch and assert on
        if std::env::var_os(STAND_IN).is_some() {
            std::thread::sleep(Duration::from_secs(600));
        }
    }

    /// A live process named `gterm`: a copy of this test binary that sleeps. Not a copy of a
    /// system binary, which macOS kills at random with `Code Signature Invalid`, and not a link to
    /// one, which keeps the system binary's name.
    fn gterm_stand_in(dir: &Path) -> Owned {
        let program = dir.join("gterm");
        fs::copy(std::env::current_exe().expect("this test binary"), &program)
            .expect("copy this test binary under the gterm name");
        let child = Command::new(&program)
            .args(["--exact", STAND_IN_BODY])
            .env(STAND_IN, "1")
            .current_dir(dir)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the gterm stand-in");
        Owned(child)
    }

    /// What the system reports about the child: its wait status and its `ps` row.
    fn report(child: &mut Owned) -> String {
        let row = Command::new("ps")
            .args([
                "-o",
                "pid=,stat=,lstart=,ucomm=",
                "-p",
                &child.pid().to_string(),
            ])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
        format!("wait status {:?}, ps row {row:?}", child.0.try_wait())
    }

    #[test]
    fn live_terminal_hosts_keeps_a_live_gterm_and_drops_the_rest() {
        let tools = tempfile::tempdir().expect("tempdir");
        let mut gterm = gterm_stand_in(tools.path());
        let plain = Owned::spawn(Path::new("/bin/sleep"), tools.path());
        let kept: Vec<u32> = live_terminal_hosts(&[plain.pid(), gterm.pid()])
            .iter()
            .map(|host| host.pid)
            .collect();
        assert_eq!(
            kept,
            vec![gterm.pid()],
            "only the live gterm host is kept: {}",
            report(&mut gterm)
        );
    }

    #[test]
    fn stop_terminal_host_does_not_signal_a_gterm_pid_with_another_start_time() {
        let tools = tempfile::tempdir().expect("tempdir");
        let mut gterm = gterm_stand_in(tools.path());
        assert!(
            is_gterm_host(gterm.pid()),
            "the stand-in must read as a gterm host: {}",
            report(&mut gterm)
        );
        let recorded = Identity {
            pid: gterm.pid(),
            start: "Thu Jan  1 00:00:00 1970".to_owned(),
        };
        assert!(
            !stop_terminal_host(&recorded),
            "a host whose start time differs from the recorded one is not this run's host"
        );
        assert!(
            matches!(gterm.0.try_wait(), Ok(None)),
            "the process that now holds the pid must not be signalled"
        );
    }

    #[test]
    fn stop_terminal_host_stops_the_host_its_identity_names() {
        let tools = tempfile::tempdir().expect("tempdir");
        let mut gterm = gterm_stand_in(tools.path());
        let host = live_terminal_hosts(&[gterm.pid()]).pop();
        let host = host.unwrap_or_else(|| panic!("a live host: {}", report(&mut gterm)));
        assert!(stop_terminal_host(&host), "a live host is signalled");
        assert!(
            matches!(gterm.0.wait().map(|status| status.success()), Ok(false)),
            "the identified host must be stopped by the signal"
        );
    }
}
