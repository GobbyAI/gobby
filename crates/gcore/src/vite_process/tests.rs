#[cfg(unix)]
use super::processes::Found;
use super::windows::{creation_flags, resolve_program};
use super::*;
use crate::process_identity::table;
use crate::test_log;
use std::collections::BTreeSet;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(unix)]
mod start;

/// The server a [`FakeProcesses`] runs, and its children. No signal reaches these pids.
const UI_PID: u32 = 4242;
const CHILD: u32 = 4243;
const STARTED: f64 = 1_700_000_000.0;
const RECORD: &str = r#"{"pid": 4242, "started_at": 1700000000.0}"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Signal {
    Terminate(u32),
    Kill(u32),
}

/// What becomes of a fake child once any time has passed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Later {
    Runs,
    Exits,
    /// It exits, and another process gets its pid, which started this many seconds later.
    Recycled(f64),
}

#[derive(Default)]
struct Activity {
    now: Duration,
    /// The server's working directory was read, which is the last thing that identifies it.
    identified: bool,
    /// The server's descendants were listed, which is the last step before a signal.
    listed: bool,
    /// Each signal sent, after how many milliseconds of sleep.
    signals: Vec<(u128, Signal)>,
    terminated_at: Option<Duration>,
    killed: BTreeSet<u32>,
}

/// What the start time of the server's pid becomes, and from when.
#[derive(Clone, Copy)]
struct Change {
    from: fn(&Activity) -> bool,
    /// That of another process, which got the pid when the server exited, or `None` when the
    /// server's own cannot be read any more.
    started: Option<f64>,
}

/// Processes that exist only here: every pid but a child's is a live Gobby web UI server,
/// so a stop that picks a wrong pid records a signal instead of sending one. Sleeping
/// moves the clock on at once.
struct FakeProcesses {
    running: bool,
    started: Option<f64>,
    change: Option<Change>,
    cmdline: Option<String>,
    cwd: Option<PathBuf>,
    children: Option<Vec<(u32, Later)>>,
    /// How long after its SIGTERM the server exits, or `None` when it ignores it.
    exits_after: Option<Duration>,
    terminate_error: Option<io::ErrorKind>,
    /// The port the server listens on.
    port: Option<u16>,
    /// The socket that holds `port`, closed once the server has exited.
    listener: Mutex<Option<TcpListener>>,
    activity: Mutex<Activity>,
}

impl FakeProcesses {
    /// A server in `web_dir` that matches [`RECORD`] and exits when it is asked to.
    fn ui(web_dir: &Path) -> Self {
        Self {
            running: true,
            started: Some(STARTED),
            change: None,
            cmdline: Some("npm run dev -- --host 127.0.0.1 --port 60889".to_owned()),
            cwd: Some(web_dir.canonicalize().expect("the web dir exists")),
            children: Some(Vec::new()),
            exits_after: Some(Duration::ZERO),
            terminate_error: None,
            port: None,
            listener: Mutex::new(None),
            activity: Mutex::new(Activity::default()),
        }
    }

    fn signals(&self) -> Vec<(u128, Signal)> {
        self.activity.lock().expect("activity").signals.clone()
    }

    fn slept_ms(&self) -> u128 {
        self.activity.lock().expect("activity").now.as_millis()
    }

    fn child(&self, pid: u32) -> Option<Later> {
        let children = self.children.as_deref().unwrap_or_default();
        children
            .iter()
            .find(|(child, _)| *child == pid)
            .map(|(_, later)| *later)
    }

    /// The change of the server's pid, once it has come.
    fn changed(&self, activity: &Activity) -> Option<Change> {
        self.change.filter(|change| (change.from)(activity))
    }

    fn alive(&self, pid: u32, activity: &Activity) -> bool {
        if activity.killed.contains(&pid) {
            return false;
        }
        match self.child(pid) {
            Some(Later::Exits) => activity.now.is_zero(),
            Some(Later::Runs | Later::Recycled(_)) => true,
            None => {
                let exited = activity
                    .terminated_at
                    .zip(self.exits_after)
                    .is_some_and(|(at, after)| activity.now >= at + after);
                self.running && !exited
            }
        }
    }

    /// Close the server's socket if it has exited.
    fn settle(&self, activity: &Activity) {
        let replaced = self
            .changed(activity)
            .is_some_and(|change| change.started.is_some());
        if replaced || !self.alive(UI_PID, activity) {
            self.listener.lock().expect("listener").take();
        }
    }
}

impl Processes for FakeProcesses {
    fn is_alive(&self, pid: u32) -> bool {
        self.alive(pid, &self.activity.lock().expect("activity"))
    }

    fn start_time(&self, pid: u32) -> Option<f64> {
        const OF_A_CHILD: f64 = STARTED + 1.0;

        let activity = self.activity.lock().expect("activity");
        match self.child(pid) {
            None => self
                .changed(&activity)
                .map_or(self.started, |change| change.started),
            Some(_) if !self.alive(pid, &activity) => None,
            Some(Later::Recycled(later)) if !activity.now.is_zero() => Some(OF_A_CHILD + later),
            Some(_) => Some(OF_A_CHILD),
        }
    }

    fn cmdline(&self, _pid: u32) -> Option<Vec<String>> {
        let cmdline = self.cmdline.as_deref()?;
        Some(cmdline.split_whitespace().map(str::to_owned).collect())
    }

    fn cwd(&self, _pid: u32) -> Option<PathBuf> {
        self.activity.lock().expect("activity").identified = true;
        self.cwd.clone()
    }

    fn children_recursive(&self, _pid: u32) -> Option<Vec<u32>> {
        self.activity.lock().expect("activity").listed = true;
        let children = self.children.as_deref()?;
        Some(children.iter().map(|(pid, _)| *pid).collect())
    }

    fn listening_on(&self, port: u16) -> Vec<u32> {
        self.port
            .filter(|held| *held == port)
            .map(|_| UI_PID)
            .into_iter()
            .collect()
    }

    fn terminate(&self, pid: u32) -> io::Result<()> {
        let mut activity = self.activity.lock().expect("activity");
        let at = activity.now;
        activity
            .signals
            .push((at.as_millis(), Signal::Terminate(pid)));
        if let Some(kind) = self.terminate_error {
            return Err(kind.into());
        }
        activity.terminated_at.get_or_insert(at);
        self.settle(&activity);
        Ok(())
    }

    fn kill(&self, pid: u32) -> io::Result<()> {
        let mut activity = self.activity.lock().expect("activity");
        let at = activity.now;
        activity.signals.push((at.as_millis(), Signal::Kill(pid)));
        activity.killed.insert(pid);
        self.settle(&activity);
        Ok(())
    }

    fn sleep(&self, duration: Duration) {
        let mut activity = self.activity.lock().expect("activity");
        activity.now += duration;
        self.settle(&activity);
    }
}

/// The operating system's processes, of which only the `known` ones may be signalled, and
/// only while they run in `directory`. A test names those it started there, so a wrong
/// start or stop fails its test and reaches no other process. By default that is none.
#[cfg(unix)]
#[derive(Default)]
struct OwnProcesses {
    directory: Option<PathBuf>,
    known: Vec<Found>,
    /// Report every pid gone, as the process table does for one still in its exit path.
    exiting: bool,
}

#[cfg(unix)]
impl OwnProcesses {
    /// Panics unless `pid` is ours. One of ours that has exited is `NotFound`.
    fn check(&self, pid: u32) -> io::Result<()> {
        let known = self.known.iter().find(|known| known.pid == pid);
        let known = known.unwrap_or_else(|| panic!("{pid} is not ours"));
        let started = table::start_time(pid).ok_or(io::ErrorKind::NotFound)?;
        assert_eq!(known.started, Some(started), "{pid} is not ours any more");
        let cwd = table::cwd(pid).ok_or(io::ErrorKind::NotFound)?;
        assert_eq!(Some(&cwd), self.directory.as_ref(), "{pid} is not ours");
        Ok(())
    }
}

#[cfg(unix)]
impl Processes for OwnProcesses {
    fn is_alive(&self, pid: u32) -> bool {
        !self.exiting && SystemProcesses.is_alive(pid)
    }

    fn start_time(&self, pid: u32) -> Option<f64> {
        SystemProcesses.start_time(pid)
    }

    fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
        SystemProcesses.cmdline(pid)
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        SystemProcesses.cwd(pid)
    }

    fn children_recursive(&self, pid: u32) -> Option<Vec<u32>> {
        SystemProcesses.children_recursive(pid)
    }

    fn listening_on(&self, port: u16) -> Vec<u32> {
        SystemProcesses.listening_on(port)
    }

    fn terminate(&self, pid: u32) -> io::Result<()> {
        self.check(pid)?;
        SystemProcesses.terminate(pid)
    }

    fn kill(&self, pid: u32) -> io::Result<()> {
        self.check(pid)?;
        SystemProcesses.kill(pid)
    }

    fn sleep(&self, duration: Duration) {
        SystemProcesses.sleep(duration);
    }
}

/// What a stop returned and did.
#[derive(Debug, PartialEq)]
struct Outcome {
    returned: bool,
    file_kept: bool,
    signals: Vec<(u128, Signal)>,
    slept_ms: u128,
}

impl Outcome {
    /// `ui.pid` was removed and nothing was signalled.
    fn unlinked() -> Self {
        Self {
            returned: true,
            file_kept: false,
            signals: Vec::new(),
            slept_ms: 0,
        }
    }

    /// The process was left alone and `ui.pid` kept.
    fn refused() -> Self {
        Self {
            returned: false,
            file_kept: true,
            signals: Vec::new(),
            slept_ms: 0,
        }
    }

    /// The server exited on SIGTERM, before the first poll.
    fn stopped() -> Self {
        Self {
            returned: true,
            file_kept: false,
            signals: vec![(0, Signal::Terminate(UI_PID))],
            slept_ms: 100,
        }
    }
}

/// Stop the server `record` names, in a Gobby home that holds nothing else.
fn stop_record(
    record: impl AsRef<[u8]>,
    web_dir: Option<&Path>,
    environment: &Environment,
    processes: &FakeProcesses,
) -> Outcome {
    let home = tempfile::tempdir().expect("temp dir");
    let pid_file = home.path().join("ui.pid");
    std::fs::write(&pid_file, record).expect("write ui.pid");
    let request = StopRequest {
        home: home.path(),
        web_dir,
        environment,
        quiet: true,
    };
    Outcome {
        returned: stop_with(&request, processes),
        file_kept: pid_file.exists(),
        signals: processes.signals(),
        slept_ms: processes.slept_ms(),
    }
}

/// [`stop_record`] for a live server that matches any record of its pid.
fn stop_live_server(record: impl AsRef<[u8]>) -> Outcome {
    let web = tempfile::tempdir().expect("temp dir");
    let processes = FakeProcesses::ui(web.path());
    stop_record(record, Some(web.path()), &Environment::new(), &processes)
}

/// Whether `condition` holds within 10 s.
fn wait_until(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// `src/gobby/cli/utils_ui.py:352-354` returns true and touches nothing. What counts as
/// protection is `is_test_protect_enabled` (`src/gobby/utils/env.py:16-28`).
#[test]
fn stop_refused_under_test_protect() {
    let web = tempfile::tempdir().expect("temp dir");
    let stop = |value: Option<&str>| {
        let environment: Environment = value
            .map(|value| ("GOBBY_TEST_PROTECT".into(), value.into()))
            .into_iter()
            .collect();
        let processes = FakeProcesses::ui(web.path());
        stop_record(RECORD, Some(web.path()), &environment, &processes)
    };

    for value in ["1", "true", " YES ", "unrecognized"] {
        let skipped = Outcome {
            returned: true,
            file_kept: true,
            signals: Vec::new(),
            slept_ms: 0,
        };
        assert_eq!(stop(Some(value)), skipped, "{value:?}");
    }
    for value in [
        None,
        Some(""),
        Some("0"),
        Some("False"),
        Some(" no "),
        Some("OFF"),
    ] {
        assert_eq!(stop(value), Outcome::stopped(), "{value:?}");
    }
}

/// `_get_ui_pid` (`src/gobby/cli/ui.py:72-83`).
#[test]
fn only_the_recorded_live_process_is_running() {
    let home = tempfile::tempdir().expect("temp dir");
    let live = FakeProcesses::ui(home.path());
    assert_eq!(running_pid(home.path(), &live), None);

    let gone = FakeProcesses {
        running: false,
        ..FakeProcesses::ui(home.path())
    };
    for (record, processes, expected) in [
        (RECORD, &live, Some(UI_PID)),
        (r#"{"pid": 4242}"#, &live, Some(UI_PID)),
        (r#"{"pid": 4242, "started_at": 1700000001.0}"#, &live, None),
        ("4242", &live, None),
        (RECORD, &gone, None),
    ] {
        let pid_file = home.path().join("ui.pid");
        std::fs::write(&pid_file, record).expect("write ui.pid");
        assert_eq!(running_pid(home.path(), processes), expected, "{record}");
        assert!(pid_file.exists());
        assert!(processes.signals().is_empty());
    }
}

/// `_npm_install_plan` (`src/gobby/cli/utils_ui.py:206-253`).
#[test]
fn the_install_reason_names_the_first_three_differences() {
    let web = tempfile::tempdir().expect("temp dir");
    let plan = || install_plan(web.path()).map(|plan| (plan.reason, plan.verb));
    assert_eq!(
        plan(),
        Some(("node_modules is missing".to_owned(), "install"))
    );

    std::fs::create_dir(web.path().join("node_modules")).expect("create node_modules");
    assert_eq!(plan(), None);

    let write = |locked: &str, installed: &str| {
        std::fs::write(web.path().join("package-lock.json"), locked).expect("write lock");
        std::fs::write(
            web.path().join("node_modules/.package-lock.json"),
            installed,
        )
        .expect("write installed lock");
    };
    write(
        r#"{"packages": {"node_modules/a": {"version": "2.0.0"}, "node_modules/c": {},
            "node_modules/d": {}, "node_modules/e": {"optional": true}}}"#,
        r#"{"packages": {"node_modules/b": {}, "node_modules/a": {"version": "1.0.0"}}}"#,
    );
    assert_eq!(
        plan(),
        Some((
            "node_modules is out of sync with package-lock.json (4: node_modules/a installed \
             1.0.0, locked 2.0.0; node_modules/b installed but not locked; node_modules/c \
             locked but not installed)"
                .to_owned(),
            "ci"
        ))
    );

    write(
        r#"{"packages": {"node_modules/a": {"version": "2.0.0"}}}"#,
        r#"{"packages": {"node_modules/a": {}}}"#,
    );
    assert_eq!(
        plan().expect("a missing version differs").0,
        "node_modules is out of sync with package-lock.json (1: node_modules/a installed \
         None, locked 2.0.0)"
    );
}

/// `src/gobby/cli/utils_ui.py:358-361`.
#[test]
fn stop_without_pid_file_succeeds() {
    let home = tempfile::tempdir().expect("temp dir");
    let processes = FakeProcesses::ui(home.path());
    let request = StopRequest {
        home: home.path(),
        web_dir: Some(home.path()),
        environment: &Environment::new(),
        quiet: true,
    };

    assert!(stop_with(&request, &processes));
    assert!(processes.signals().is_empty());
}

/// JSON, but not an object: `src/gobby/cli/utils_ui.py:34-35` and `:365-369`.
#[test]
fn legacy_integer_record_unlinked_not_signalled() {
    assert_eq!(stop_live_server("4242"), Outcome::unlinked());
}

/// Not JSON. Python's `int()` reads it as 4242 (`src/gobby/cli/utils_ui.py:32-33`) and may
/// signal that pid. Nothing writes such a record, so here it is malformed.
#[test]
fn integer_text_with_leading_zero_unlinked_not_signalled() {
    assert_eq!(stop_live_server("04242"), Outcome::unlinked());
}

/// Read by `int()` in Python, as [`integer_text_with_leading_zero_unlinked_not_signalled`].
#[test]
fn integer_text_with_plus_sign_unlinked_not_signalled() {
    assert_eq!(stop_live_server("+4242"), Outcome::unlinked());
}

/// Read by `int()` in Python, as [`integer_text_with_leading_zero_unlinked_not_signalled`].
#[test]
fn integer_text_with_underscore_unlinked_not_signalled() {
    assert_eq!(stop_live_server("4_242"), Outcome::unlinked());
}

/// `kill` with pid 0 signals the caller's own process group. Python calls pid 0 alive and
/// goes on to its checks (`src/gobby/cli/utils_ui.py:371-393`).
#[test]
fn record_with_pid_zero_unlinked_not_signalled() {
    assert_eq!(
        stop_live_server(r#"{"pid": 0, "started_at": 1700000000.0}"#),
        Outcome::unlinked()
    );
}

/// `kill` with a negative pid signals a process group. Python raises out of the stop
/// (`src/gobby/cli/utils_ui.py:371`).
#[test]
fn record_with_negative_pid_unlinked_not_signalled() {
    assert_eq!(
        stop_live_server(r#"{"pid": -4242, "started_at": 1700000000.0}"#),
        Outcome::unlinked()
    );
}

/// `_read_ui_pid_record` (`src/gobby/cli/utils_ui.py:28-42`) raises for each of these, and
/// `:365-369` then unlinks the file.
#[test]
fn stop_garbage_pid_file_unlinked() {
    let records: [&[u8]; 14] = [
        b"",
        b"not json",
        b"\xff\xfe",
        b"null",
        b"\"4242\"",
        b"[4242]",
        b"{}",
        br#"{"pid": null}"#,
        br#"{"pid": "4242"}"#,
        br#"{"pid": true}"#,
        br#"{"pid": 4242.0}"#,
        br#"{"pid": 4242"#,
        br#"{"pid": 4242, "started_at": "1700000000.0"}"#,
        br#"{"pid": 4242, "started_at": [1700000000.0]}"#,
    ];
    for record in records {
        assert_eq!(
            stop_live_server(record),
            Outcome::unlinked(),
            "{}",
            String::from_utf8_lossy(record)
        );
    }
}

/// `stop` is [`stop_with`] on the operating system's processes. A record that names none
/// keeps it from signalling any.
#[test]
fn stop_reads_the_given_home() {
    let home = tempfile::tempdir().expect("temp dir");
    let pid_file = home.path().join("ui.pid");
    std::fs::write(&pid_file, "not json").expect("write ui.pid");

    assert!(stop(&StopRequest {
        home: home.path(),
        web_dir: None,
        environment: &Environment::new(),
        quiet: true,
    }));
    assert!(!pid_file.exists());
}

/// `src/gobby/cli/utils_ui.py:371-375`. No process has a pid above 32 bits, and cutting
/// one down to 32 bits would name another process: 4242, in the second record.
#[test]
fn stop_record_of_no_process_unlinked() {
    let web = tempfile::tempdir().expect("temp dir");
    let gone = FakeProcesses {
        running: false,
        ..FakeProcesses::ui(web.path())
    };

    assert_eq!(
        stop_record(RECORD, Some(web.path()), &Environment::new(), &gone),
        Outcome::unlinked()
    );
    assert_eq!(
        stop_live_server(r#"{"pid": 4294971538, "started_at": 1700000000.0}"#),
        Outcome::unlinked()
    );
}

/// `_process_start_matches` (`src/gobby/cli/utils_ui.py:57-63`) accepts less than 1.0 s
/// either way, and any start when none was recorded. `isinstance(True, int)` holds, so a
/// `started_at` of true reads as 1.0 (`:39-42`).
#[test]
fn stop_start_time_mismatch_keeps_file() {
    let web = tempfile::tempdir().expect("temp dir");
    let stop = |record: &str, started: Option<f64>| {
        let processes = FakeProcesses {
            started,
            ..FakeProcesses::ui(web.path())
        };
        stop_record(record, Some(web.path()), &Environment::new(), &processes)
    };

    for (record, started) in [
        (RECORD, Some(STARTED + 1.0)),
        (RECORD, Some(STARTED - 1.0)),
        (RECORD, Some(STARTED + 3600.0)),
        (RECORD, None),
        (r#"{"pid": 4242, "started_at": true}"#, Some(STARTED)),
    ] {
        assert_eq!(
            (stop(record, started), record, started),
            (Outcome::refused(), record, started)
        );
    }
    for (record, started) in [
        (RECORD, Some(STARTED)),
        (RECORD, Some(STARTED + 0.75)),
        (RECORD, Some(STARTED - 0.75)),
        (r#"{"pid": 4242, "started_at": 1700000000}"#, Some(STARTED)),
        (r#"{"pid": 4242, "started_at": true}"#, Some(1.5)),
        (r#"{"pid": 4242, "started_at": null}"#, Some(STARTED)),
        (r#"{"pid": 4242}"#, Some(STARTED)),
    ] {
        assert_eq!(
            (stop(record, started), record, started),
            (Outcome::stopped(), record, started)
        );
    }
}

/// `_is_gobby_ui_process` (`src/gobby/cli/utils_ui.py:141-153`). Without a web source
/// folder `find_web_dir` gives `None` (`:378`), which skips the comparison at `:148` but
/// not the reading at `:144`.
#[test]
fn stop_wrong_cmdline_or_cwd_refused() {
    let root = tempfile::tempdir().expect("temp dir");
    let web = root.path().join("web");
    std::fs::create_dir(&web).expect("create web");
    let elsewhere = root.path().canonicalize().expect("the root exists");
    let stop = |cmdline: Option<&str>, cwd: Option<&Path>, web_dir: Option<&Path>| {
        let processes = FakeProcesses {
            cmdline: cmdline.map(str::to_owned),
            cwd: cwd.map(Path::to_owned),
            ..FakeProcesses::ui(&web)
        };
        stop_record(RECORD, web_dir, &Environment::new(), &processes)
    };
    let here = web.canonicalize().expect("web exists");
    let vite = Some("node node_modules/.bin/vite");

    for cmdline in [
        Some(""),
        Some("node server.js"),
        Some("npm run build"),
        Some("npm exec dev"),
        Some("yarn run dev"),
        None,
    ] {
        assert_eq!(
            stop(cmdline, Some(&here), Some(&web)),
            Outcome::refused(),
            "{cmdline:?}"
        );
    }
    for (cwd, web_dir) in [
        (Some(elsewhere.as_path()), Some(web.as_path())),
        (None, Some(web.as_path())),
        (None, None),
    ] {
        assert_eq!(
            stop(vite, cwd, web_dir),
            Outcome::refused(),
            "{cwd:?} for {web_dir:?}"
        );
    }
    for (cmdline, cwd, web_dir) in [
        (vite, &here, Some(web.as_path())),
        (Some("NPM Run Dev"), &here, Some(web.as_path())),
        (Some("/opt/VITE/server"), &here, Some(web.as_path())),
        (vite, &elsewhere, None),
    ] {
        assert_eq!(
            stop(cmdline, Some(cwd), web_dir),
            Outcome::stopped(),
            "{cmdline:?} in {cwd:?} for {web_dir:?}"
        );
    }
}

/// The messages of `src/gobby/cli/utils_ui.py:381-392`, which `quiet` silences.
#[test]
fn stop_refusals_are_logged_unless_quiet() {
    let web = tempfile::tempdir().expect("temp dir");
    let home = tempfile::tempdir().expect("temp dir");
    std::fs::write(home.path().join("ui.pid"), RECORD).expect("write ui.pid");
    let environment = Environment::new();
    let logged = |processes: &FakeProcesses, quiet: bool| -> Vec<String> {
        let request = StopRequest {
            home: home.path(),
            web_dir: Some(web.path()),
            environment: &environment,
            quiet,
        };
        let (_, records) = test_log::capture(|| stop_with(&request, processes));
        records.iter().map(test_log::Captured::line).collect()
    };
    let recycled = FakeProcesses {
        started: Some(STARTED + 60.0),
        ..FakeProcesses::ui(web.path())
    };
    let other = FakeProcesses {
        cmdline: Some("node server.js".to_owned()),
        ..FakeProcesses::ui(web.path())
    };

    assert_eq!(
        logged(&recycled, false),
        ["WARN: Refusing to stop PID 4242 from ui.pid: process start time does not match"]
    );
    assert_eq!(
        logged(&other, false),
        ["WARN: Refusing to stop PID 4242 from ui.pid: process identity does not match Gobby UI"]
    );
    for processes in [&recycled, &other] {
        assert_eq!(logged(processes, true), Vec::<String>::new());
    }
}

/// `src/gobby/cli/utils_ui.py:394-429`: SIGTERM to the server alone, a look every 0.1 s
/// for 5.0 s, SIGKILL to the captured children still running, then to the server with
/// 0.5 s to die. psutil 6.1.1 compares a child's start time before it signals it
/// (`Process.is_running`, `psutil/__init__.py:622`), so a recycled pid is spared.
#[test]
fn stop_polls_every_100_ms_for_5_s_and_waits_500_ms_after_the_last_kill() {
    let web = tempfile::tempdir().expect("temp dir");
    let stop = |exits_after: Option<Duration>| {
        let processes = FakeProcesses {
            exits_after,
            children: Some(vec![
                (CHILD, Later::Runs),
                (CHILD + 1, Later::Exits),
                (CHILD + 2, Later::Recycled(99.0)),
            ]),
            ..FakeProcesses::ui(web.path())
        };
        stop_record(RECORD, Some(web.path()), &Environment::new(), &processes)
    };

    assert_eq!(
        stop(Some(Duration::from_millis(250))),
        Outcome {
            returned: true,
            file_kept: false,
            signals: vec![(0, Signal::Terminate(UI_PID)), (300, Signal::Kill(CHILD))],
            slept_ms: 300,
        }
    );
    assert_eq!(
        stop(None),
        Outcome {
            returned: true,
            file_kept: false,
            signals: vec![
                (0, Signal::Terminate(UI_PID)),
                (5000, Signal::Kill(CHILD)),
                (5000, Signal::Kill(UI_PID)),
            ],
            slept_ms: 5500,
        }
    );
}

/// A server that exits under the stop counts as stopped (`src/gobby/cli/utils_ui.py:396-404`),
/// and one that may not be signalled as not stopped (`:434-437`).
#[test]
fn stop_of_a_server_that_exited_or_may_not_be_signalled() {
    let web = tempfile::tempdir().expect("temp dir");
    let stop = |children: Option<Vec<(u32, Later)>>, terminate_error: Option<io::ErrorKind>| {
        let processes = FakeProcesses {
            children,
            terminate_error,
            ..FakeProcesses::ui(web.path())
        };
        stop_record(RECORD, Some(web.path()), &Environment::new(), &processes)
    };
    let asked = vec![(0, Signal::Terminate(UI_PID))];
    let children = Some(vec![(CHILD, Later::Runs)]);

    assert_eq!(stop(None, None), Outcome::unlinked());
    assert_eq!(
        stop(children.clone(), Some(io::ErrorKind::NotFound)),
        Outcome {
            signals: asked.clone(),
            ..Outcome::unlinked()
        }
    );
    assert_eq!(
        stop(children, Some(io::ErrorKind::PermissionDenied)),
        Outcome {
            signals: asked,
            ..Outcome::refused()
        }
    );
}

/// Stop a server with a child. Neither exits on SIGTERM, and the start time of the server's
/// pid becomes `started` when `from` first holds.
fn stop_changing_server(from: fn(&Activity) -> bool, started: Option<f64>) -> Outcome {
    let web = tempfile::tempdir().expect("temp dir");
    let processes = FakeProcesses {
        change: Some(Change { from, started }),
        exits_after: None,
        children: Some(vec![(CHILD, Later::Runs)]),
        ..FakeProcesses::ui(web.path())
    };
    stop_record(RECORD, Some(web.path()), &Environment::new(), &processes)
}

/// [`stop_changing_server`] when another process gets the pid: one that started an hour after
/// the server, and one that started so soon after it that `ui.pid` fits both.
fn stop_replaced_server(from: fn(&Activity) -> bool) -> [Outcome; 2] {
    [3600.0, 0.5].map(|later| stop_changing_server(from, Some(STARTED + later)))
}

/// Python signals the bare pid (`src/gobby/cli/utils_ui.py:401`). Here a server that exited
/// before its SIGTERM is one that Python finds gone there (`:402-404`), also when its pid is
/// in use again. The descendants listed for that pid can be the other process's.
#[test]
fn stop_spares_a_process_that_got_the_pid_before_sigterm() {
    assert_eq!(
        [
            stop_replaced_server(|stop| stop.identified),
            stop_replaced_server(|stop| stop.listed),
        ],
        [
            [Outcome::unlinked(), Outcome::unlinked()],
            [Outcome::unlinked(), Outcome::unlinked()],
        ]
    );
}

/// The server exited, so the wait ends (`src/gobby/cli/utils_ui.py:408-412`) and its child is
/// killed.
#[test]
fn stop_spares_a_process_that_got_the_pid_during_the_polls() {
    let stopped = || Outcome {
        returned: true,
        file_kept: false,
        signals: vec![(0, Signal::Terminate(UI_PID)), (300, Signal::Kill(CHILD))],
        slept_ms: 300,
    };
    assert_eq!(
        stop_replaced_server(|stop| stop.now >= Duration::from_millis(250)),
        [stopped(), stopped()]
    );
}

/// The server exits after the last poll, while its child is killed. Python looks at the bare
/// pid once more and kills it (`src/gobby/cli/utils_ui.py:421-424`).
#[test]
fn stop_spares_a_process_that_got_the_pid_before_the_last_kill() {
    let stopped = || Outcome {
        returned: true,
        file_kept: false,
        signals: vec![(0, Signal::Terminate(UI_PID)), (5000, Signal::Kill(CHILD))],
        slept_ms: 5000,
    };
    assert_eq!(
        stop_replaced_server(|stop| stop.killed.contains(&CHILD)),
        [stopped(), stopped()]
    );
}

/// Python goes on when `ui.pid` has no start time either (`src/gobby/cli/utils_ui.py:58-59`).
/// Here a live process without one is never signalled, since it cannot be told from another
/// that gets its pid.
#[test]
fn stop_of_a_live_server_with_an_unreadable_start_time_refused() {
    let web = tempfile::tempdir().expect("temp dir");
    let stop = |record: &str| {
        let processes = FakeProcesses {
            started: None,
            ..FakeProcesses::ui(web.path())
        };
        stop_record(record, Some(web.path()), &Environment::new(), &processes)
    };
    let records = [
        r#"{"pid": 4242}"#,
        r#"{"pid": 4242, "started_at": null}"#,
        RECORD,
    ];

    assert_eq!(
        records.map(stop),
        [Outcome::refused(), Outcome::refused(), Outcome::refused()]
    );
}

/// As [`stop_of_a_live_server_with_an_unreadable_start_time_refused`], for a server whose
/// start time could be read at first. It may still run, so it does not count as stopped. The
/// descendants of such a pid cannot be listed either, for which Python removes the file
/// (`src/gobby/cli/utils_ui.py:394-398`).
#[test]
fn stop_of_a_server_whose_start_time_becomes_unreadable_keeps_file() {
    let web = tempfile::tempdir().expect("temp dir");
    let unreadable = FakeProcesses {
        change: Some(Change {
            from: |stop| stop.identified,
            started: None,
        }),
        children: None,
        ..FakeProcesses::ui(web.path())
    };
    let asked = Outcome {
        returned: false,
        file_kept: true,
        signals: vec![(0, Signal::Terminate(UI_PID)), (5000, Signal::Kill(CHILD))],
        slept_ms: 5000,
    };
    assert_eq!(
        [
            stop_record(RECORD, Some(web.path()), &Environment::new(), &unreadable),
            stop_changing_server(|stop| stop.listed, None),
            stop_changing_server(|stop| stop.now >= Duration::from_millis(250), None),
        ],
        [Outcome::refused(), Outcome::refused(), asked]
    );
}

/// A pid without a process has no start time either, but it is the stopped case of
/// `src/gobby/cli/utils_ui.py:371-375`.
#[test]
fn stop_of_a_gone_server_unlinked_without_a_start_time() {
    let web = tempfile::tempdir().expect("temp dir");
    let stop = |record: &str| {
        let gone = FakeProcesses {
            running: false,
            started: None,
            ..FakeProcesses::ui(web.path())
        };
        stop_record(record, Some(web.path()), &Environment::new(), &gone)
    };

    assert_eq!(
        [r#"{"pid": 4242}"#, RECORD].map(stop),
        [Outcome::unlinked(), Outcome::unlinked()]
    );
}

/// psutil 6.1.1 takes a child for the same process only with the very same creation time
/// (`Process.__eq__`, `psutil/__init__.py:430-450`).
#[test]
fn stop_spares_a_process_that_got_the_pid_of_a_child_within_a_second() {
    let web = tempfile::tempdir().expect("temp dir");
    let processes = FakeProcesses {
        children: Some(vec![
            (CHILD, Later::Runs),
            (CHILD + 1, Later::Recycled(0.5)),
        ]),
        ..FakeProcesses::ui(web.path())
    };
    assert_eq!(
        stop_record(RECORD, Some(web.path()), &Environment::new(), &processes),
        Outcome {
            returned: true,
            file_kept: false,
            signals: vec![(0, Signal::Terminate(UI_PID)), (100, Signal::Kill(CHILD))],
            slept_ms: 100,
        }
    );
}

/// `_find_gobby_ui_port_holder` (`src/gobby/cli/utils_ui.py:156-175`) takes a listening
/// socket of either IP version and no connected one. Another program may listen on the same
/// port number of another address, so this looks only for its own pid.
#[test]
fn listeners_are_found_by_port() {
    let listens = |port| {
        SystemProcesses
            .listening_on(port)
            .contains(&std::process::id())
    };
    let port = |listener: &TcpListener| listener.local_addr().expect("an address").port();
    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind IPv4");
    let held = port(&v4);
    let client = TcpStream::connect((Ipv4Addr::LOCALHOST, held)).expect("connect");
    let (accepted, _) = v4.accept().expect("accept");

    assert!(listens(held), "the IPv4 listener");
    let connected = client.local_addr().expect("an address").port();
    assert!(!listens(connected), "the connected client");
    // The accepted connection keeps the listener's port.
    drop(v4);
    assert!(!listens(held), "the dropped listener");
    drop(accepted);

    // Bound last, because it may get the number of one of the ports above.
    let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).expect("bind IPv6");
    assert!(listens(port(&v6)), "the IPv6 listener");
}

/// Shell processes that run while a file exists, or that [`Server`] ends. Dropping this
/// removes the file and waits for them, so a failed test leaves none behind.
#[cfg(unix)]
struct Running {
    directory: tempfile::TempDir,
}

#[cfg(unix)]
impl Running {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temp dir");
        std::fs::write(directory.path().join("running"), "").expect("write running");
        Self { directory }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    /// The pids the processes wrote, in the order they started.
    fn pids(&self) -> Vec<u32> {
        let written = std::fs::read_to_string(self.path().join("pids")).unwrap_or_default();
        written
            .lines()
            .filter_map(|line| line.parse().ok())
            .collect()
    }

    fn all_gone(&self) -> bool {
        self.pids().into_iter().all(|pid| !table::is_alive(pid))
    }

    fn end(&self) {
        let _ = std::fs::remove_file(self.path().join("running"));
        let gone = wait_until(|| self.all_gone());
        if !std::thread::panicking() {
            assert!(gone, "still running: {:?}", self.pids());
        }
    }
}

#[cfg(unix)]
impl Drop for Running {
    fn drop(&mut self) {
        self.end();
    }
}

/// A server and a child of its own that ignores SIGTERM. The server does too when `$2` is
/// `ignore`. Its `$0` is `vite`, so its command line reads as a web UI server's. Both run
/// until the server's stdin is closed, and once both pids are written they start nothing
/// more, so a stop finds no process but these two.
#[cfg(unix)]
const SERVER: &str = r#"
[ "$2" = ignore ] && trap '' TERM
exec 3<&0
sh -c 'trap "" TERM; echo $$ >>"$1/pids"; read -r _' child "$1" <&3 &
while [ -e "$1/running" ] && [ ! -s "$1/pids" ]; do sleep 0.01; done
echo $$ >>"$1/pids"
read -r _
"#;

#[cfg(unix)]
struct Server {
    process: std::process::Child,
    running: Running,
    /// The server and its child, as they were when both had started.
    known: Vec<Found>,
}

#[cfg(unix)]
impl Server {
    /// Start the server in `web_dir` and wait until it and its child ignore what they are
    /// to ignore.
    fn start(web_dir: &Path, on_terminate: &str) -> Self {
        use std::process::{Command, Stdio};

        let running = Running::new();
        let process = Command::new("sh")
            .args(["-c", SERVER, "vite"])
            .arg(running.path())
            .arg(on_terminate)
            .current_dir(web_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sh starts");
        let mut server = Self {
            process,
            running,
            known: Vec::new(),
        };
        assert!(wait_until(|| server.running.pids().len() == 2));
        let pids = server.running.pids();
        assert_eq!(pids[1], server.process.id());
        // Both run until stdin is closed, so these are their own start times.
        server.known = pids
            .into_iter()
            .map(|pid| Found::new(&SystemProcesses, pid))
            .collect();
        server
    }
}

#[cfg(unix)]
impl Drop for Server {
    fn drop(&mut self) {
        drop(self.process.stdin.take());
        self.running.end();
        let _ = self.process.wait();
    }
}

/// Stop a real server through its `ui.pid`. Returns what the stop returned and how long
/// it took, with whether `ui.pid` is left and the signal that ended the server.
#[cfg(unix)]
fn stop_real_server(on_terminate: &str) -> (Server, bool, Duration, bool, Option<i32>) {
    use std::os::unix::process::ExitStatusExt;

    let root = tempfile::tempdir().expect("temp dir");
    let web = root.path().join("web");
    let link = root.path().join("link");
    std::fs::create_dir(&web).expect("create web");
    std::os::unix::fs::symlink(&web, &link).expect("link to web");
    let mut server = Server::start(&web, on_terminate);
    let pid = server.process.id();
    let record = serde_json::json!({"pid": pid, "started_at": table::start_time(pid)});
    let pid_file = root.path().join("ui.pid");
    std::fs::write(&pid_file, record.to_string()).expect("write ui.pid");

    let processes = OwnProcesses {
        directory: Some(web.canonicalize().expect("web exists")),
        known: server.known.clone(),
        exiting: false,
    };
    let request = StopRequest {
        home: root.path(),
        // Both paths are resolved before they are compared.
        web_dir: Some(&link),
        environment: &Environment::new(),
        quiet: true,
    };

    let clock = Instant::now();
    let returned = stop_with(&request, &processes);
    let took = clock.elapsed();

    let status = server.process.try_wait().expect("the server is our child");
    let signal = status.and_then(|status| status.signal());
    (server, returned, took, pid_file.exists(), signal)
}

/// The guard of every real stop: it lets no signal through to a process in its folder that
/// it was not given, nor to one that started at another time than the one it was given.
#[cfg(unix)]
#[test]
fn own_processes_refuse_a_stranger_in_their_folder() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::process::{Command, Stdio};

    let folder = tempfile::tempdir().expect("temp dir");
    // `cat` runs until its stdin is closed, which dropping its `Child` does too.
    let start = || {
        Command::new("cat")
            .current_dir(folder.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("cat starts")
    };
    let mut ours = start();
    let mut stranger = start();
    let recycled = Found {
        pid: stranger.id(),
        started: table::start_time(stranger.id()).map(|started| started - 0.5),
    };
    let refuses = |known: Found| {
        let processes = OwnProcesses {
            directory: Some(folder.path().canonicalize().expect("the folder exists")),
            known: vec![known],
            exiting: false,
        };
        let signals = [OwnProcesses::terminate, OwnProcesses::kill];
        signals.map(|signal| {
            catch_unwind(AssertUnwindSafe(|| signal(&processes, stranger.id()))).is_err()
        })
    };

    let refused = [
        refuses(Found::new(&SystemProcesses, ours.id())),
        refuses(recycled),
    ];
    let alive = table::is_alive(stranger.id());
    // Waiting closes stdin first. A signal sent above would be the status here.
    let status = stranger.wait().expect("the stranger is our child");
    ours.wait().expect("cat is our child");

    assert!(alive, "the stranger ended: {status}");
    assert!(status.success(), "the stranger was signalled: {status}");
    assert_eq!(refused, [[true; 2]; 2], "terminate and kill");
}

/// `src/gobby/cli/utils_ui.py:400-419`: the server gets SIGTERM and its children do not.
/// They are killed as soon as it is gone.
#[cfg(unix)]
#[test]
fn stop_term_poll_kill_children() {
    let (server, returned, took, file_kept, signal) = stop_real_server("default");

    assert_eq!(
        (returned, file_kept, signal),
        (true, false, Some(libc::SIGTERM))
    );
    assert!(took < Duration::from_secs(5), "took {took:?}");
    assert!(
        wait_until(|| server.running.all_gone()),
        "the child outlived the stop"
    );
}

/// `src/gobby/cli/utils_ui.py:407-429`: a server that ignores SIGTERM is dead and `ui.pid`
/// gone when the stop returns, after 5.0 s and 0.5 s.
#[cfg(unix)]
#[test]
fn stop_reaps_and_unlinks_pid() {
    let (server, returned, took, file_kept, signal) = stop_real_server("ignore");

    assert_eq!(
        (returned, file_kept, signal),
        (true, false, Some(libc::SIGKILL))
    );
    assert!(took >= Duration::from_millis(5500), "took {took:?}");
    assert!(
        wait_until(|| server.running.all_gone()),
        "the child outlived the stop"
    );
}

/// npm for Windows installs `npm`, `npm.cmd` and `npm.ps1` side by side.
#[test]
fn windows_pure_parts_find_npm_cmd() {
    let path = std::env::join_paths(["one", "two", "three"]).expect("a PATH");
    let files = ["one/npm", "two/npm", "two/npm.cmd", "two/npm.ps1"];
    let resolve = |files: &[&str], extensions: Option<&str>| {
        let mut environment = Environment::from([("Path".into(), path.clone())]);
        if let Some(extensions) = extensions {
            environment.insert("PathExt".into(), extensions.into());
        }
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        // Windows file names match in any case.
        resolve_program("npm", &environment, |path| {
            files.contains(&PathBuf::from(path.to_string_lossy().to_lowercase()))
        })
        .map(|path| PathBuf::from(path.to_string_lossy().to_lowercase()))
    };
    let npm = Some(Path::new("two").join("npm.cmd"));

    assert_eq!(resolve(&files, Some(".COM;.EXE;.BAT;.CMD")), npm);
    assert_eq!(resolve(&files, None), npm, "the default has .CMD");
    // An earlier directory wins over an earlier extension.
    assert_eq!(
        resolve(&["two/npm.cmd", "three/npm.exe"], Some(".EXE;.CMD")),
        npm
    );
    assert_eq!(
        resolve(&["two/npm.cmd", "two/npm.exe"], Some(".CMD;.EXE")),
        npm
    );
    assert_eq!(resolve(&["one/npm"], Some(".CMD")), None);
}

/// A child in a new process group gets no Ctrl-C from the console it was started in.
#[test]
fn windows_pure_parts_start_a_process_group() {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;

    assert_eq!(
        creation_flags() & CREATE_NEW_PROCESS_GROUP,
        CREATE_NEW_PROCESS_GROUP
    );
}

/// `npm.cmd` runs in a `cmd.exe` that starts `ping`, so killing the first process alone
/// would leave one running.
#[cfg(windows)]
#[test]
fn job_kill_takes_tree() {
    let root = tempfile::tempdir().expect("temp dir");
    let [web, home, bin] = ["web", "home", "bin"].map(|name| root.path().join(name));
    for directory in [&web.join("node_modules"), &home, &bin] {
        std::fs::create_dir_all(directory).expect("create dir");
    }
    std::fs::write(bin.join("npm.cmd"), "@ping -n 60 127.0.0.1 >nul\r\n").expect("write npm");
    let system = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths([bin].into_iter().chain(std::env::split_paths(&system)));
    let mut environment: Environment = std::env::vars_os()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("PATH"))
        .collect();
    environment.insert("PATH".into(), path.expect("a PATH"));
    let free = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("bind");
    let port = free.local_addr().expect("an address").port();
    drop(free);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let request = SpawnRequest {
        host: "127.0.0.1",
        port,
        web_dir: &web,
        previous_web_dir: Some(&web),
        home: &home,
        log_file: &home.join("logs").join("ui.log"),
        daemon_port: 61001,
        ws_port: 61002,
        environment: &environment,
    };

    let server = runtime.block_on(spawn(request, &())).expect("npm started");
    let pid = server.child.id().expect("npm is running");
    let children = || table::children_recursive(pid).unwrap_or_default();
    assert!(wait_until(|| !children().is_empty()), "ping started");
    let tree = children();
    assert!(!server.tree.is_gone(), "the job still has processes");
    server.tree.kill().expect("the job is killed");

    assert!(wait_until(|| {
        let mut pids = tree.iter().chain([&pid]);
        pids.all(|pid| !table::is_alive(*pid))
    }));
    assert!(wait_until(|| server.tree.is_gone()), "the job is empty");
}
