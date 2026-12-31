//! Starts against a fake `npm`, a shell script in a temp dir. The `PATH` each test passes
//! in holds no other `npm`. What a start ends is either fake or its own child, which it
//! reaches through [`ProcessTree`], so none of them signals a real process by pid.

use super::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const DAEMON_PORT: u16 = 61001;
const WS_PORT: u16 = 61002;

/// Records how it was called beside itself, under the name of its first argument. Then it
/// runs `<first argument>.body` if there is one. `npm run` goes on until `running` is gone.
const NPM: &str = r#"#!/bin/sh
state=${0%/*}
echo $$ >>"$state/pids"
env -0 >"$state/$1.env"
pwd -P >"$state/$1.cwd"
printf '%s\n' "$@" >"$state/$1.args"
if [ "$1" = run ]; then
    IFS= read -r line
    printf '%s' "$line" >"$state/run.stdin"
fi
echo "$1 out"
echo "$1 err" >&2
echo "$1" >>"$state/calls"
if [ -e "$state/$1.body" ]; then
    . "$state/$1.body"
fi
if [ "$1" = run ]; then
    while [ -e "$state/running" ]; do sleep 0.05; done
fi
"#;

/// Starts a child that outlives its parent, then runs on until `running` is gone.
const WITH_CHILD: &str = r#"
sh -c 'echo $$ >>"$1/pids"; while [ -e "$1/running" ]; do sleep 0.05; done' child "$state" &
while [ -e "$state/running" ]; do sleep 0.05; done
"#;

/// A fake `npm`, a web source folder whose dependencies are installed, and a Gobby home.
struct Fixture {
    npm: Running,
    /// The folder a previous server must run in, which is the one Vite starts in unless a
    /// test changes it.
    previous_web: PathBuf,
    root: tempfile::TempDir,
    environment: Environment,
    port: u16,
}

/// What a start returned and logged. Its runtime lives as long as its child.
struct Started {
    server: Option<UiServer>,
    lines: Vec<String>,
    runtime: tokio::runtime::Runtime,
}

impl Fixture {
    fn new() -> Self {
        let npm = Running::new();
        let script = npm.path().join("npm");
        std::fs::write(&script, NPM).expect("write npm");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("npm is executable");
        let root = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(root.path().join("web").join("node_modules")).expect("create web");
        std::fs::create_dir(root.path().join("home")).expect("create home");
        let path = format!("{}:/usr/bin:/bin", npm.path().display());
        let environment = Environment::from([
            ("PATH".into(), path.into()),
            ("HOME".into(), root.path().into()),
            ("KEPT".into(), "as it is".into()),
        ]);
        let free = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("bind");
        let port = free.local_addr().expect("an address").port();
        Self {
            npm,
            previous_web: root.path().join("web"),
            root,
            environment,
            port,
        }
    }

    fn web(&self) -> PathBuf {
        self.root.path().join("web")
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn log_file(&self) -> PathBuf {
        self.home().join("logs").join("ui.log")
    }

    fn pid_file(&self) -> PathBuf {
        self.home().join("ui.pid")
    }

    /// Give the web folder these lock files, the second in `node_modules`.
    fn lock(&self, locked: Option<&str>, installed: Option<&str>) {
        let web = self.web();
        for (path, text) in [
            (web.join("package-lock.json"), locked),
            (
                web.join("node_modules").join(".package-lock.json"),
                installed,
            ),
        ] {
            if let Some(text) = text {
                std::fs::write(path, text).expect("write a lock file");
            }
        }
    }

    fn remove_node_modules(&self) {
        std::fs::remove_dir_all(self.web().join("node_modules")).expect("remove node_modules");
    }

    /// Have `npm <verb>` run `body` as its last part.
    fn body(&self, verb: &str, body: &str) {
        std::fs::write(self.npm.path().join(format!("{verb}.body")), body).expect("write a body");
    }

    fn start(&self) -> Started {
        self.start_with(&(), Arc::new(OwnProcesses::default()))
    }

    fn start_with(&self, gate: &dyn StartGate, processes: Arc<dyn Processes>) -> Started {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let (server, lines) = capture(|| runtime.block_on(self.start_async(gate, processes)));
        Started {
            server,
            lines,
            runtime,
        }
    }

    async fn start_async(
        &self,
        gate: &dyn StartGate,
        processes: Arc<dyn Processes>,
    ) -> Option<UiServer> {
        let request = SpawnRequest {
            host: "127.0.0.1",
            port: self.port,
            web_dir: &self.web(),
            previous_web_dir: Some(&self.previous_web),
            home: &self.home(),
            log_file: &self.log_file(),
            daemon_port: DAEMON_PORT,
            ws_port: WS_PORT,
            environment: &self.environment,
        };
        spawn_with(request, gate, processes).await
    }

    fn recorded_calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.npm.path().join("calls")).unwrap_or_default();
        calls.lines().map(str::to_owned).collect()
    }

    /// The first argument of each `npm` call. A server left running has recorded its own.
    fn calls(&self, started: &Started) -> Vec<String> {
        if started.server.is_some() {
            assert!(
                wait_until(|| self.recorded_calls().iter().any(|verb| verb == "run")),
                "a server left running never recorded its run"
            );
        }
        self.recorded_calls()
    }

    /// What `npm <verb>` recorded under `what`.
    fn recorded(&self, verb: &str, what: &str) -> String {
        let path = self.npm.path().join(format!("{verb}.{what}"));
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path:?}: {error}"))
    }

    /// The environment of `npm <verb>`, without what a shell sets for itself.
    fn recorded_environment(&self, verb: &str) -> Environment {
        self.recorded(verb, "env")
            .split_terminator('\0')
            .filter_map(|variable| variable.split_once('='))
            .filter(|(name, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(name))
            .map(|(name, value)| (name.into(), value.into()))
            .collect()
    }

    fn web_resolved(&self) -> String {
        let web = self.web().canonicalize().expect("web exists");
        format!("{}\n", web.display())
    }
}

/// Run `f` and return the lines this module logged while it ran.
fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    let (result, records) = test_log::capture(f);
    let lines = records
        .iter()
        .filter(|record| record.target.contains("vite_process"))
        .map(test_log::Captured::line)
        .collect();
    (result, lines)
}

/// Standard input that holds a line, until this is dropped. The test runner's own is
/// empty, so a child that inherited it would look like one that got the null device.
struct StdinWithLine {
    saved: std::os::fd::OwnedFd,
}

impl StdinWithLine {
    fn new() -> Self {
        use std::io::Write;
        use std::os::fd::AsFd;

        let saved = std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .expect("stdin is open");
        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(b"inherited\n").expect("write a line");
        set_stdin(&reader);
        Self { saved }
    }
}

impl Drop for StdinWithLine {
    fn drop(&mut self) {
        set_stdin(&self.saved);
    }
}

fn set_stdin(source: &impl std::os::fd::AsRawFd) {
    // SAFETY: `source` is open for the whole call, and descriptor 0 is owned by no value.
    let replaced = unsafe { libc::dup2(source.as_raw_fd(), libc::STDIN_FILENO) };
    assert_eq!(
        replaced,
        libc::STDIN_FILENO,
        "{}",
        io::Error::last_os_error()
    );
}

/// `src/gobby/cli/utils_ui.py:304-324`: `npm` is the started process itself, in a session
/// of its own, with the null device as stdin. Both outputs go to `ui.log`, whose folder is
/// created (`:119`).
#[test]
fn spawn_args_cwd_stdin_session() {
    let fixture = Fixture::new();
    let stdin = StdinWithLine::new();
    let started = fixture.start();
    drop(stdin);

    assert_eq!(fixture.calls(&started), ["run"], "{:?}", started.lines);
    let port = fixture.port;
    assert_eq!(
        fixture.recorded("run", "args"),
        format!("run\ndev\n--\n--host\n127.0.0.1\n--port\n{port}\n")
    );
    assert_eq!(fixture.recorded("run", "cwd"), fixture.web_resolved());
    assert_eq!(fixture.recorded("run", "stdin"), "");
    let pid = started.server.as_ref().and_then(|server| server.child.id());
    let pid = pid.expect("the server runs");
    assert_eq!(fixture.npm.pids(), [pid]);
    // SAFETY: getsid only reads, and takes any pid.
    let session = unsafe { libc::getsid(pid as libc::pid_t) };
    assert_eq!(session, pid as libc::pid_t);
    assert_eq!(
        std::fs::read_to_string(fixture.log_file()).ok().as_deref(),
        Some("run out\nrun err\n")
    );
}

/// `src/gobby/cli/utils_ui.py:312-315` adds three names for Vite and replaces them if they
/// are there. The install gets none of them (`:292`). Nothing else of this process's own
/// environment reaches either.
#[test]
fn env_exact_keys_after_clear() {
    let mut fixture = Fixture::new();
    fixture.remove_node_modules();
    let base = fixture.environment.clone();
    fixture
        .environment
        .insert("GOBBY_UI_HOST".into(), "stale".into());
    let started = fixture.start();

    assert_eq!(
        fixture.calls(&started),
        ["install", "run"],
        "{:?}",
        started.lines
    );
    assert_eq!(
        fixture.recorded_environment("install"),
        fixture.environment,
        "the install"
    );
    let mut expected = base;
    for (name, value) in [
        ("GOBBY_DAEMON_PORT", "61001"),
        ("GOBBY_WS_PORT", "61002"),
        ("GOBBY_UI_HOST", "127.0.0.1"),
    ] {
        expected.insert(name.into(), value.into());
    }
    assert_eq!(fixture.recorded_environment("run"), expected, "Vite");
}

/// What a start calls when the lock files are `locked` and `installed`, and why it
/// installs. An install fails here, which ends the start.
fn install_for(locked: Option<&str>, installed: Option<&str>) -> (Vec<String>, Vec<String>) {
    let fixture = Fixture::new();
    fixture.lock(locked, installed);
    fixture.body("ci", "exit 1");
    fixture.body("install", "exit 1");
    let started = fixture.start();
    let calls = fixture.calls(&started);
    let reasons = started
        .lines
        .iter()
        .filter_map(|line| line.strip_prefix("DEBUG: Installing web UI dependencies: "))
        .map(str::to_owned)
        .collect();
    (calls, reasons)
}

/// `_lock_mismatch` and `_lock_differences` (`src/gobby/cli/utils_ui.py:202-244`) find no
/// difference in an optional package that is not installed, nor in the root entry, and
/// compare nothing without a `package-lock.json`.
#[test]
fn install_skipped_when_lock_matches() {
    let cases = [
        (
            Some(r#"{"packages": {"": {"version": "1"}, "node_modules/a": {"version": "1.0.0"}}}"#),
            Some(r#"{"packages": {"node_modules/a": {"version": "1.0.0"}}}"#),
        ),
        (
            Some(
                r#"{"packages": {"node_modules/a": {"optional": true},
                    "node_modules/b": {"devOptional": true},
                    "node_modules/c": {"peerOptional": true}}}"#,
            ),
            Some(r#"{"packages": {}}"#),
        ),
        (None, None),
    ];
    for (locked, installed) in cases {
        assert_eq!(
            install_for(locked, installed),
            (vec!["run".to_owned()], Vec::new()),
            "{locked:?} against {installed:?}"
        );
    }
}

/// `src/gobby/cli/utils_ui.py:229-230`.
#[test]
fn install_when_node_modules_missing() {
    let fixture = Fixture::new();
    fixture.remove_node_modules();
    fixture.lock(Some(r#"{"packages": {}}"#), None);
    let started = fixture.start();

    assert_eq!(fixture.calls(&started), ["ci", "run"]);
    let reason = "DEBUG: Installing web UI dependencies: node_modules is missing";
    assert!(
        started.lines.iter().any(|line| line == reason),
        "{:?}",
        started.lines
    );
}

/// Lock differences trigger installation and log only the difference count.
#[test]
fn install_when_lock_differs() {
    let cases = [
        (
            r#"{"packages": {"node_modules/a": {"version": "2.0.0"}}}"#,
            r#"{"packages": {"node_modules/a": {"version": "1.0.0"}}}"#,
            1,
        ),
        (
            r#"{"packages": {"node_modules/a": {"version": "2.0.0"}}}"#,
            r#"{"packages": {"node_modules/a": {}}}"#,
            1,
        ),
        (
            r#"{"packages": {}}"#,
            r#"{"packages": {"node_modules/a": {"version": "1.0.0"}}}"#,
            1,
        ),
        (
            r#"{"packages": {"node_modules/a": {"optional": false}}}"#,
            r#"{"packages": {}}"#,
            1,
        ),
        (
            r#"{"packages": {"node_modules/a": {"version": "2.0.0"},
                "node_modules/c": {}, "node_modules/d": {}}}"#,
            r#"{"packages": {"node_modules/a": {"version": "1.0.0"}, "node_modules/b": {}}}"#,
            4,
        ),
    ];
    for (locked, installed, differences) in cases {
        assert_eq!(
            install_for(Some(locked), Some(installed)),
            (
                vec!["ci".to_owned()],
                vec![format!(
                    "node_modules is out of sync with package-lock.json ({differences} differences)"
                )]
            ),
            "{locked} against {installed}"
        );
    }
}

/// `src/gobby/cli/utils_ui.py:234-240`.
#[test]
fn install_when_lock_unreadable() {
    let empty = r#"{"packages": {}}"#;
    let one = r#"{"packages": {"node_modules/a": {}}}"#;
    let cases = [
        (empty, None),
        ("{", Some(empty)),
        (empty, Some("{")),
        ("{}", Some(empty)),
        (empty, Some("[]")),
        (r#"{"packages": []}"#, Some(one)),
        (r#"{"packages": {"node_modules/a": 1}}"#, Some(one)),
    ];
    for (locked, installed) in cases {
        let reason =
            "could not read package-lock.json and node_modules/.package-lock.json to compare";
        assert_eq!(
            install_for(Some(locked), installed),
            (vec!["ci".to_owned()], vec![reason.to_owned()]),
            "{locked} against {installed:?}"
        );
    }
}

/// `src/gobby/cli/utils_ui.py:252` and `:292`. Python reads the install's output while it
/// waits, so an install that writes more than a pipe holds still ends.
#[test]
fn npm_ci_with_lock_else_install() {
    for (locked, verb) in [(Some("{}"), "ci"), (None, "install")] {
        let fixture = Fixture::new();
        fixture.remove_node_modules();
        fixture.lock(locked, None);
        fixture.body(
            verb,
            "head -c 200000 /dev/zero; head -c 200000 /dev/zero >&2",
        );
        let started = fixture.start();

        assert_eq!(fixture.calls(&started), [verb, "run"]);
        assert_eq!(fixture.recorded(verb, "args"), format!("{verb}\n"));
        assert_eq!(fixture.recorded(verb, "cwd"), fixture.web_resolved());
    }
}

/// `src/gobby/cli/utils_ui.py:300-302`.
#[test]
fn install_failure_logged_no_spawn() {
    let fixture = Fixture::new();
    fixture.remove_node_modules();
    fixture.body("install", "exit 1");
    let started = fixture.start();

    assert_eq!(fixture.calls(&started), ["install"]);
    assert!(started.server.is_none());
    let warning = started
        .lines
        .last()
        .expect("installation failure diagnostic");
    assert!(warning.starts_with("ERROR: Failed to install UI dependencies"));
    assert!(warning.contains("exit_code=1"));
    assert!(!warning.contains("install err"));
    assert!(!fixture.pid_file().exists());
    assert!(!fixture.log_file().exists());
}

/// `src/gobby/cli/utils_ui.py:343-345` and `:296-298`. The start that needs no install
/// comes first, so an implementation that looked past the given `PATH` fails there.
#[test]
fn missing_npm_is_logged() {
    let mut fixture = Fixture::new();
    std::fs::remove_file(fixture.npm.path().join("npm")).expect("remove npm");
    fixture
        .environment
        .insert("PATH".into(), fixture.npm.path().into());

    let started = fixture.start();
    assert!(started.server.is_none());
    let last = started.lines.last().map(String::as_str);
    assert!(
        last.is_some_and(|line| line.starts_with("ERROR: Failed to spawn UI server")),
        "{:?}",
        started.lines
    );

    fixture.remove_node_modules();
    let started = fixture.start();
    assert!(started.server.is_none());
    assert_eq!(
        started.lines.last().map(String::as_str),
        Some("ERROR: npm not found - install Node.js/npm and ensure it is on PATH")
    );
}

/// `src/gobby/cli/utils_ui.py:292-295`. The clock is paused. It moves on by itself when
/// nothing is left to run, which the blocking wait below puts off until the install and
/// its child are up.
#[test]
fn install_timeout_120s() {
    let fixture = Fixture::new();
    fixture.remove_node_modules();
    fixture.lock(Some("{}"), None);
    fixture.body("ci", WITH_CHILD);
    let pids = fixture.npm.path().join("pids");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("a runtime");

    let ((server, took), lines) = capture(|| {
        runtime.block_on(async {
            let ready = tokio::task::spawn_blocking(move || {
                wait_until(|| {
                    std::fs::read_to_string(&pids).is_ok_and(|pids| pids.lines().count() == 2)
                })
            });
            let clock = tokio::time::Instant::now();
            let server = fixture
                .start_async(&(), Arc::new(OwnProcesses::default()))
                .await;
            let took = clock.elapsed();
            assert!(
                ready.await.expect("the install waiter"),
                "the install and its child never both started"
            );
            (server, took)
        })
    });

    assert_eq!(
        lines.last().map(String::as_str),
        Some("ERROR: UI dependency installation timed out after 120s")
    );
    assert!(server.is_none());
    assert_eq!(fixture.recorded_calls(), ["ci"]);
    assert!(
        (120..122).contains(&took.as_secs()),
        "timed out after {took:?}"
    );
    assert_eq!(fixture.npm.pids().len(), 2, "the install and its child ran");
    assert!(
        wait_until(|| fixture.npm.all_gone()),
        "the install outlived its limit"
    );
}

/// `_open_ui_log_handler` (`src/gobby/cli/utils_ui.py:115-138`) with the limits of
/// `src/gobby/cli/utils.py:59-60`. Python counts the newline of the record it asks about,
/// so the log rotates at one byte under 5 MiB.
#[test]
fn log_rotated_5mib_3_backups() {
    const OUTPUT: &str = "run out\nrun err\n";
    let after_start_with_log_of = |size: u64| {
        let fixture = Fixture::new();
        let log = fixture.log_file();
        let backup = |number: u8| log.with_file_name(format!("ui.log.{number}"));
        std::fs::create_dir(fixture.home().join("logs")).expect("create logs");
        std::fs::write(&log, "current").expect("write ui.log");
        let file = std::fs::File::options().write(true).open(&log);
        file.and_then(|file| file.set_len(size))
            .expect("grow ui.log");
        for number in 1..=3 {
            std::fs::write(backup(number), number.to_string()).expect("write a backup");
        }
        let started = fixture.start();
        let calls = fixture.calls(&started);

        // Each file's size and first byte.
        let files: Vec<_> = std::iter::once(log.clone())
            .chain((1..=4).map(backup))
            .map(|path| {
                let bytes = std::fs::read(path).ok()?;
                Some((bytes.len() as u64, char::from(*bytes.first()?)))
            })
            .collect();
        (calls, files)
    };
    let run = vec!["run".to_owned()];
    let output = OUTPUT.len() as u64;
    let [one, two, three] = ['1', '2', '3'].map(|number| Some((1, number)));

    assert_eq!(
        after_start_with_log_of(5_242_879),
        (
            run.clone(),
            vec![Some((output, 'r')), Some((5_242_879, 'c')), one, two, None]
        )
    );
    assert_eq!(
        after_start_with_log_of(5_242_878),
        (
            run,
            vec![Some((5_242_878 + output, 'c')), one, two, three, None]
        )
    );
}

/// `_write_ui_pid_record` (`src/gobby/cli/utils_ui.py:45-54`) writes null for a start time
/// that cannot be read.
#[test]
fn pid_json_written() {
    let record = |processes: Arc<dyn Processes>| {
        let fixture = Fixture::new();
        let started = fixture.start_with(&(), processes);
        let pid = started.server.as_ref().and_then(|server| server.child.id());
        let record = std::fs::read(fixture.pid_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        (pid, pid.and_then(table::start_time), record)
    };

    let (pid, started_at, written) = record(Arc::new(OwnProcesses::default()));
    assert!(written.is_some(), "ui.pid is written");
    assert!(pid.is_some() && started_at.is_some());
    assert_eq!(
        written,
        Some(serde_json::json!({"pid": pid, "started_at": started_at}))
    );

    let web = tempfile::tempdir().expect("temp dir");
    let unreadable = FakeProcesses {
        started: None,
        ..FakeProcesses::ui(web.path())
    };
    let (pid, _, written) = record(Arc::new(unreadable));
    assert_eq!(
        written,
        Some(serde_json::json!({"pid": pid, "started_at": null}))
    );
}

/// `src/gobby/cli/utils_ui.py:328-336` looks once, after 1.0 s.
#[test]
fn early_exit_is_logged_and_leaves_no_pid_file() {
    let fixture = Arc::new(Fixture::new());
    fixture.body("run", "exit 3");
    let started = start_once(
        &fixture,
        |fixture| matches!(fixture.npm.pids().as_slice(), [pid] if !table::is_alive(*pid)),
    );

    assert_eq!(fixture.calls(&started), ["run"]);
    assert!(started.server.is_none());
    let warning = started.lines.last().expect("early exit diagnostic");
    assert!(warning.starts_with("ERROR: UI server process exited immediately"));
    assert!(warning.contains("exit_code=3"));
    assert!(!warning.contains(fixture.log_file().to_str().unwrap()));
    assert!(!fixture.pid_file().exists());
}

/// The process table drops a pid while the process is still in its exit path, before a wait
/// can reap it. A start that sees the pid gone waits for the exit instead of keeping it.
#[test]
fn an_exit_the_table_reports_before_the_wait_is_an_early_exit() {
    let fixture = Arc::new(Fixture::new());
    fixture.body("run", "sleep 0.2\nexit 3");
    let exiting = OwnProcesses {
        exiting: true,
        ..OwnProcesses::default()
    };
    let started = start_once_with(
        &fixture,
        |fixture| fixture.recorded_calls() == ["run"],
        exiting,
    );

    assert!(started.server.is_none());
    let warning = started.lines.last().expect("early exit diagnostic");
    assert!(warning.starts_with("ERROR: UI server process exited immediately"));
    assert!(warning.contains("exit_code=3"));
    assert!(!fixture.pid_file().exists());
}

/// A lookup that fails reads as a pid gone too. A child that still runs once the wait for its
/// exit is over is the server.
#[test]
fn a_running_child_the_table_cannot_find_is_kept() {
    let fixture = Arc::new(Fixture::new());
    let exiting = OwnProcesses {
        exiting: true,
        ..OwnProcesses::default()
    };
    let started = start_once_with(
        &fixture,
        |fixture| fixture.recorded_calls() == ["run"],
        exiting,
    );

    let pid = started.server.as_ref().and_then(|server| server.child.id());
    assert!(pid.is_some(), "{:?}", started.lines);
    let record = std::fs::read_to_string(fixture.pid_file()).expect("ui.pid is written");
    let record: serde_json::Value = serde_json::from_str(&record).expect("ui.pid is JSON");
    assert_eq!(record["pid"], serde_json::json!(pid));
}

/// Start on a paused clock. It moves on by itself when nothing is left to run, which a
/// blocking wait puts off until `ready` holds, so the look after 1.0 s comes after that.
fn start_once(fixture: &Arc<Fixture>, ready: fn(&Fixture) -> bool) -> Started {
    start_once_with(fixture, ready, OwnProcesses::default())
}

fn start_once_with(
    fixture: &Arc<Fixture>,
    ready: fn(&Fixture) -> bool,
    processes: OwnProcesses,
) -> Started {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("a runtime");
    let waiting = Arc::clone(fixture);
    let (server, lines) = capture(|| {
        runtime.block_on(async {
            let readied = tokio::task::spawn_blocking(move || wait_until(|| ready(&waiting)));
            let server = fixture.start_async(&(), Arc::new(processes)).await;
            // The paused clock holds still only while this waiter runs, so a waiter that gave
            // up let the start see npm before it was ready.
            assert!(
                readied.await.expect("the readiness waiter"),
                "npm never reached the state this start waits for"
            );
            server
        })
    });
    Started {
        server,
        lines,
        runtime,
    }
}

/// Python logs the same error (`src/gobby/cli/utils_ui.py:343-345`) and leaves Vite running,
/// where no later stop finds it. `running` is still there when the start returns, so only the
/// start can have ended `npm` and its child.
#[test]
fn unwritable_pid_file_ends_vite() {
    let fixture = Arc::new(Fixture::new());
    fixture.body("run", WITH_CHILD);
    // No file can be written over a folder, whoever the user is.
    std::fs::create_dir(fixture.pid_file()).expect("create a folder named ui.pid");
    let started = start_once(&fixture, |fixture| fixture.npm.pids().len() == 2);

    assert!(started.server.is_none());
    assert_eq!(fixture.npm.pids().len(), 2, "npm and its child ran");
    assert!(
        wait_until(|| fixture.npm.all_gone()),
        "Vite outlived the start"
    );
    let last = started.lines.last().map(String::as_str);
    assert!(
        last.is_some_and(|line| line.starts_with("ERROR: Could not record UI server PID")),
        "{:?}",
        started.lines
    );
    assert!(
        std::fs::read(fixture.pid_file()).is_err(),
        "a record is left"
    );
}

/// Python looks at `npm` alone (`src/gobby/cli/utils_ui.py:330-336`) and leaves what it had
/// started. `running` is still there when the start returns, so only the start can have ended
/// the child.
#[test]
fn early_exit_ends_what_npm_had_started() {
    const EXITS_BEFORE_ITS_CHILD: &str = r#"
sh -c 'echo $$ >>"$1/pids"; while [ -e "$1/running" ]; do sleep 0.05; done' child "$state" &
while [ -e "$state/running" ] && [ "$(wc -l <"$state/pids")" -lt 2 ]; do sleep 0.01; done
exit 3
"#;
    let fixture = Arc::new(Fixture::new());
    fixture.body("run", EXITS_BEFORE_ITS_CHILD);
    let started = start_once(&fixture, |fixture| {
        let pids = fixture.npm.pids();
        pids.len() == 2 && !table::is_alive(pids[0])
    });

    assert!(started.server.is_none());
    let last = started.lines.last().map(String::as_str);
    assert!(
        last.is_some_and(|line| {
            line.contains("UI server process exited immediately") && line.contains("exit_code=3")
        }),
        "{:?}",
        started.lines
    );
    assert_eq!(fixture.npm.pids().len(), 2, "npm and its child ran");
    assert!(
        wait_until(|| fixture.npm.all_gone()),
        "the child outlived the start"
    );
}

/// `src/gobby/cli/utils_ui.py:267` stops the recorded server first. That frees the port
/// here, so the start looks for no holder and sends nothing more.
#[test]
fn previous_server_is_stopped_first() {
    let fixture = Fixture::new();
    std::fs::write(fixture.pid_file(), RECORD).expect("write ui.pid");
    let previous = Arc::new(port_held_by(&fixture, FakeProcesses::ui(&fixture.web())));
    let started = fixture.start_with(&(), previous.clone());

    assert_eq!(previous.signals(), [(0, Signal::Terminate(UI_PID))]);
    assert_eq!(fixture.calls(&started), ["run"], "{:?}", started.lines);
    let pid = started.server.as_ref().and_then(|server| server.child.id());
    let record = std::fs::read_to_string(fixture.pid_file()).expect("ui.pid is written");
    let record: serde_json::Value = serde_json::from_str(&record).expect("ui.pid is JSON");
    assert_eq!(record["pid"], serde_json::json!(pid));
}

/// The stop at `src/gobby/cli/utils_ui.py:267` looks for the web folder without the
/// configuration (`:378`), so it can compare with another folder than the one Vite starts in.
#[test]
fn previous_server_is_compared_with_its_own_web_folder() {
    let start_with_previous_in = |folder: fn(&Fixture) -> PathBuf| {
        let mut fixture = Fixture::new();
        fixture.previous_web = fixture.root.path().join("elsewhere");
        std::fs::create_dir(&fixture.previous_web).expect("create elsewhere");
        std::fs::write(fixture.pid_file(), RECORD).expect("write ui.pid");
        let previous = Arc::new(FakeProcesses::ui(&folder(&fixture)));
        let started = fixture.start_with(&(), previous.clone());
        (previous.signals(), fixture.calls(&started))
    };
    let run = vec!["run".to_owned()];

    assert_eq!(
        start_with_previous_in(|fixture| fixture.previous_web.clone()),
        (vec![(0, Signal::Terminate(UI_PID))], run.clone())
    );
    assert_eq!(start_with_previous_in(Fixture::web), (Vec::new(), run));
}

/// `holder` with the fixture's port bound until it exits.
fn port_held_by(fixture: &Fixture, holder: FakeProcesses) -> FakeProcesses {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, fixture.port)).expect("bind");
    FakeProcesses {
        port: Some(fixture.port),
        listener: Mutex::new(Some(listener)),
        ..holder
    }
}

/// `src/gobby/cli/utils_ui.py:277-285` and `_terminate_ui_process` (`:178-199`): SIGTERM to
/// the holder, SIGKILL after 3 s to what is left of its tree, then up to 5.0 s for the port.
#[test]
fn port_holder_gobby_ui_terminated() {
    let start = |exits_after: Option<Duration>| {
        let fixture = Fixture::new();
        let holder = FakeProcesses {
            exits_after,
            children: Some(vec![(CHILD, Later::Runs), (CHILD + 1, Later::Exits)]),
            ..FakeProcesses::ui(&fixture.web())
        };
        let holder = Arc::new(port_held_by(&fixture, holder));
        let started = fixture.start_with(&(), holder.clone());
        let found = format!(
            "INFO: Stopping existing Gobby UI process on port {}: PID 4242",
            fixture.port
        );
        let logged = started.lines.contains(&found);
        (fixture.calls(&started), holder.signals(), logged)
    };
    let run = vec!["run".to_owned()];

    assert_eq!(
        start(Some(Duration::from_millis(200))),
        (
            run.clone(),
            vec![(0, Signal::Terminate(UI_PID)), (3000, Signal::Kill(CHILD))],
            true
        )
    );
    let (calls, signals, logged) = start(None);
    assert_eq!((calls, logged), (run, true));
    assert_eq!(signals[0], (0, Signal::Terminate(UI_PID)));
    let mut killed = signals[1..].to_vec();
    killed.sort_by_key(|(_, signal)| format!("{signal:?}"));
    assert_eq!(
        killed,
        [(3000, Signal::Kill(UI_PID)), (3000, Signal::Kill(CHILD))]
    );
}

/// psutil 6.1.1 signals a process only while its pid and creation time are the very same
/// (`psutil/__init__.py:430-450`, `:622-636`). Here the holder exits, and a process that
/// started half a second after it gets its pid: before the SIGTERM, or while the start waits
/// for it to exit. One of its children goes the same way.
#[test]
fn process_that_got_the_pid_of_the_port_holder_untouched() {
    let start = |from: fn(&Activity) -> bool| {
        let fixture = Fixture::new();
        let holder = FakeProcesses {
            change: Some(Change {
                from,
                started: Some(STARTED + 0.5),
            }),
            exits_after: None,
            children: Some(vec![(CHILD, Later::Recycled(0.5))]),
            ..FakeProcesses::ui(&fixture.web())
        };
        let holder = Arc::new(port_held_by(&fixture, holder));
        let started = fixture.start_with(&(), holder.clone());
        (fixture.calls(&started), holder.signals())
    };
    let run = vec!["run".to_owned()];

    assert_eq!(
        [
            start(|activity| activity.identified),
            start(|activity| activity.listed),
            start(|activity| activity.now >= Duration::from_secs(1)),
        ],
        [
            (run.clone(), Vec::new()),
            (run.clone(), Vec::new()),
            (run, vec![(0, Signal::Terminate(UI_PID))]),
        ]
    );
}

/// A holder without a start time cannot be told from another process that gets its pid.
#[test]
fn port_holder_with_an_unreadable_start_time_untouched() {
    let fixture = Fixture::new();
    let holder = FakeProcesses {
        started: None,
        ..FakeProcesses::ui(&fixture.web())
    };
    let holder = Arc::new(port_held_by(&fixture, holder));
    let started = fixture.start_with(&(), holder.clone());

    assert_eq!(
        (
            holder.signals(),
            started.server.is_some(),
            started.lines.last()
        ),
        (
            Vec::new(),
            false,
            Some(&format!(
                "ERROR: Port {} still in use after cleanup - aborting UI server spawn",
                fixture.port
            ))
        )
    );
    assert!(fixture.recorded_calls().is_empty());
}

/// `src/gobby/cli/utils_ui.py:281-285`. The holder is gone, but another process has taken
/// its port.
#[test]
fn port_still_held_after_cleanup_ends_the_start() {
    let fixture = Fixture::new();
    let _other = TcpListener::bind((Ipv4Addr::UNSPECIFIED, fixture.port)).expect("bind");
    let holder = Arc::new(FakeProcesses {
        port: Some(fixture.port),
        ..FakeProcesses::ui(&fixture.web())
    });
    let started = fixture.start_with(&(), holder.clone());

    assert_eq!(
        started.lines.last(),
        Some(&format!(
            "ERROR: Port {} still in use after cleanup - aborting UI server spawn",
            fixture.port
        ))
    );
    assert!(started.server.is_none());
    assert_eq!(holder.signals(), [(0, Signal::Terminate(UI_PID))]);
    assert!(holder.slept_ms() >= 5000, "waited {} ms", holder.slept_ms());
    assert!(fixture.recorded_calls().is_empty());
}

/// `src/gobby/cli/utils_ui.py:269-276`: nothing is signalled unless a process that reads as
/// a web UI server, in this web folder, listens on the port.
#[test]
fn non_gobby_port_holder_untouched() {
    let start = |change: fn(&mut FakeProcesses)| {
        let fixture = Fixture::new();
        let mut holder = port_held_by(&fixture, FakeProcesses::ui(&fixture.web()));
        change(&mut holder);
        let holder = Arc::new(holder);
        let started = fixture.start_with(&(), holder.clone());
        assert_eq!(
            started.lines,
            [format!(
                "ERROR: Port {} is in use by a non-Gobby UI process; aborting UI server spawn",
                fixture.port
            )]
        );
        assert!(started.server.is_none());
        assert!(holder.signals().is_empty(), "{:?}", holder.signals());
        assert!(fixture.recorded_calls().is_empty());
    };

    start(|other| other.cmdline = Some("python3 -m http.server".to_owned()));
    start(|unreadable| unreadable.cmdline = None);
    start(|elsewhere| elsewhere.cwd = Some(std::env::temp_dir()));
    start(|not_the_listener| not_the_listener.port = None);
}

/// A gate that ends the start at one of its steps.
struct EndsAt<'a> {
    step: usize,
    reached: AtomicUsize,
    trees: AtomicUsize,
    fixture: &'a Fixture,
}

impl StartGate for EndsAt<'_> {
    fn admit(&self, step: &mut dyn FnMut() -> Option<ProcessTree>) -> bool {
        if self.reached.fetch_add(1, Ordering::SeqCst) < self.step {
            if step().is_some() {
                self.trees.fetch_add(1, Ordering::SeqCst);
            }
            return true;
        }
        // Let a Vite that was started say so before it is ended.
        if self.trees.load(Ordering::SeqCst) == 2 {
            assert!(
                wait_until(|| self.fixture.recorded_calls().len() == 2),
                "the started Vite never recorded its call"
            );
        }
        false
    }
}

/// An ended start starts nothing more, writes neither the log nor `ui.pid`, and ends and
/// reaps the Vite it started. `npm` runs until `running` is gone, so only the start can
/// have ended it.
#[test]
fn ended_start_leaves_nothing_running() {
    let start = |step: usize| {
        let fixture = Fixture::new();
        fixture.remove_node_modules();
        let gate = EndsAt {
            step,
            reached: AtomicUsize::new(0),
            trees: AtomicUsize::new(0),
            fixture: &fixture,
        };
        let started = fixture.start_with(&gate, Arc::new(OwnProcesses::default()));
        let gone = fixture.npm.all_gone();
        let trees = gate.trees.load(Ordering::SeqCst);
        let files = (fixture.log_file().exists(), fixture.pid_file().exists());
        let running = started.server.is_some() || !gone;
        (fixture.recorded_calls(), trees, files, running)
    };

    assert_eq!(
        start(2),
        (
            vec!["install".to_owned(), "run".to_owned()],
            2,
            (true, false),
            false
        ),
        "ended before ui.pid"
    );
    assert_eq!(
        start(1),
        (vec!["install".to_owned()], 1, (false, false), false),
        "ended before Vite"
    );
    assert_eq!(
        start(0),
        (Vec::new(), 0, (false, false), false),
        "ended before the install"
    );
}

/// `npm` starts Vite as a child of its own, so ending `npm` alone would leave it running.
#[test]
fn tree_kill_takes_the_whole_group() {
    use std::os::unix::process::ExitStatusExt;

    let fixture = Fixture::new();
    fixture.body("run", WITH_CHILD);
    let mut started = fixture.start();
    let server = started.server.as_mut().expect("the server runs");
    assert!(
        wait_until(|| fixture.npm.pids().len() == 2),
        "npm and its child run"
    );

    server.tree.kill().expect("the group is signalled");

    let status = started
        .runtime
        .block_on(server.child.wait())
        .expect("npm is our child");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(
        wait_until(|| fixture.npm.all_gone()),
        "the child outlived its group"
    );
}

/// The end of `npm` alone is not the end of the server it started. Nobody but `init` can
/// reap that one, so the tree's end comes some time after the kill.
#[test]
fn tree_is_gone_only_after_its_last_member() {
    let fixture = Fixture::new();
    fixture.body("run", WITH_CHILD);
    let mut started = fixture.start();
    let server = started.server.as_mut().expect("the server runs");
    assert!(
        wait_until(|| fixture.npm.pids().len() == 2),
        "npm and its child run"
    );
    started
        .runtime
        .block_on(server.child.kill())
        .expect("npm is killed and reaped");

    let gone = server.tree.is_gone();

    let running = fixture.npm.pids().into_iter().map(table::is_alive);
    assert_eq!(running.collect::<Vec<_>>(), [false, true]);
    assert!(!gone, "gone, though npm's child runs");

    // The group's id is still its own, because npm's child is in it.
    server.tree.kill().expect("the group is signalled");
    assert!(wait_until(|| server.tree.is_gone()), "not gone after 10 s");
    assert!(fixture.npm.all_gone());
}

/// A zombie holds the group's id. Linux can signal a group of zombies, and macOS answers that
/// it may not.
#[test]
fn tree_of_a_zombie_is_not_gone() {
    let fixture = Fixture::new();
    let mut started = fixture.start();
    let server = started.server.as_mut().expect("the server runs");
    let leader = server.child.id().expect("npm is not reaped");
    server.tree.kill().expect("the group is signalled");
    assert!(wait_until(|| !table::is_alive(leader)), "npm runs on");

    // The `sleep` that npm waits for is in the group too, and can end after npm. The signal is
    // refused once only npm's zombie is left.
    #[cfg(target_os = "macos")]
    assert!(
        wait_until(|| server
            .tree
            .kill()
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)),
        "the group of a zombie still takes a signal"
    );
    assert!(!server.tree.is_gone(), "gone, though npm is not reaped");

    started
        .runtime
        .block_on(server.child.wait())
        .expect("npm is our child");
    assert!(wait_until(|| server.tree.is_gone()), "not gone after 10 s");
}

#[test]
fn pid_file_is_removed() {
    let fixture = Fixture::new();
    std::fs::write(fixture.pid_file(), RECORD).expect("write ui.pid");

    let removed = remove_pid_file(&fixture.home());

    assert!(removed.is_ok(), "{removed:?}");
    assert!(!fixture.pid_file().exists());
}

#[test]
fn missing_pid_file_counts_as_removed() {
    let fixture = Fixture::new();

    let removed = remove_pid_file(&fixture.home());

    assert!(removed.is_ok(), "{removed:?}");
}
