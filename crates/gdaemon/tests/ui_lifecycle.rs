//! The web UI family's Vite server, started and stopped through the calls the daemon's lease
//! makes: `start_families`, `activate_families` and `deactivate_families`.
//!
//! Vite is a fake `npm`, a shell script in a temp dir that the family's `PATH` names first. The
//! Gobby home is a temp dir, and the UI port was free a moment before. After a stop, each test
//! looks at the processes and at `ui.pid` as the call returns, and waits for nothing first.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::{
    ActivationEntry, OrdinaryFailure, StopMode, activate_families, deactivate_families,
    start_families,
};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::process_identity::table;
use gobby_core::vite_process::Environment;
use gobby_daemon::family_start::FAMILY_STOP_BUDGET;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan};
use gobby_daemon::ui_serving::{Surroundings, UiFamily};
use serde_json::{Value, json};
use tokio::time::Instant;

const DAEMON_PORT: u16 = 61001;
const WS_PORT: u16 = 61002;

/// How long a test waits for what should come.
const LIMIT: Duration = Duration::from_secs(10);

/// What the stop phase reports for a hook it cut off.
const CUT_OFF: &str = "deactivate exceeded the stop deadline";

/// Records how it was called beside itself, under the name of its first argument. Then it runs
/// `<first argument>.body` if there is one. `npm run` goes on until `running` is gone. `pids`
/// holds every process that says it started, and `leaders` those that lead a group.
const NPM: &str = r#"#!/bin/sh
state=${0%/*}
echo $$ >>"$state/leaders"
echo $$ >>"$state/pids"
env -0 >"$state/$1.env"
pwd -P >"$state/$1.cwd"
printf '%s\n' "$@" >"$state/$1.args"
echo "$1" >>"$state/calls"
if [ -e "$state/$1.body" ]; then
    . "$state/$1.body"
fi
if [ "$1" = run ]; then
    while [ -e "$state/running" ]; do sleep 0.05; done
fi
"#;

/// Notes a SIGTERM and goes on, beside a child that ignores it, until `running` is gone.
const STUBBORN: &str = r#"
trap 'echo TERM >>"$state/signals"' TERM
sh -c 'trap "" TERM; echo $$ >>"$1/pids"; while [ -e "$1/running" ]; do sleep 0.05; done' child "$state" &
while [ -e "$state/running" ]; do sleep 0.05; done
"#;

/// Exits with an error once its child runs, which goes on until `running` is gone.
const EXITS_BEFORE_ITS_CHILD: &str = r#"
sh -c 'echo $$ >>"$1/pids"; while [ -e "$1/running" ]; do sleep 0.05; done' child "$state" &
while [ -e "$state/running" ] && [ "$(wc -l <"$state/pids")" -lt 2 ]; do sleep 0.01; done
exit 3
"#;

/// The fake `npm` and what it started. Dropping this ends them all and waits for them, so a
/// failed test leaves none behind.
struct Npm(tempfile::TempDir);

impl Npm {
    fn new() -> Self {
        let npm = Self(tempfile::tempdir().expect("temp dir"));
        let script = npm.path("npm");
        std::fs::write(&script, NPM).expect("write npm");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("npm is executable");
        std::fs::write(npm.path("running"), "").expect("write running");
        npm
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn lines(&self, name: &str) -> Vec<String> {
        let written = std::fs::read_to_string(self.path(name)).unwrap_or_default();
        written.lines().map(str::to_owned).collect()
    }

    fn ids(&self, name: &str) -> Vec<u32> {
        let lines = self.lines(name);
        lines.iter().filter_map(|line| line.parse().ok()).collect()
    }

    /// Have every process end by itself.
    fn end(&self) {
        let _ = std::fs::remove_file(self.path("running"));
    }
}

impl Drop for Npm {
    fn drop(&mut self) {
        self.end();
        let deadline = std::time::Instant::now() + LIMIT;
        while self.ids("pids").into_iter().any(table::is_alive) {
            if std::time::Instant::now() > deadline {
                assert!(
                    std::thread::panicking(),
                    "still running: {:?}",
                    self.ids("pids")
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// What there is of a Vite server and its install.
#[derive(Debug, Default, PartialEq)]
struct Left {
    processes: Vec<u32>,
    /// The process groups with a member, one that nobody has waited for yet included.
    groups: Vec<u32>,
    pid_file: bool,
}

fn group_has_a_member(leader: u32) -> bool {
    let group = libc::pid_t::try_from(leader).expect("a pid");
    // SAFETY: signal 0 only asks whether the group is there.
    let answer = unsafe { libc::kill(-group, 0) };
    answer == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// A fake `npm`, a Gobby home, a checkout whose web dependencies are installed, and another web
/// source folder like it.
struct Fixture {
    npm: Npm,
    root: tempfile::TempDir,
    /// The folder the daemon runs in, below the temp dir.
    cwd: &'static str,
    backend: RouteBackend,
    port: u16,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temp dir");
        for folder in [
            "checkout/src/gobby/install/shared",
            "checkout/web/node_modules",
            "elsewhere/node_modules",
            "home",
            "plain",
        ] {
            std::fs::create_dir_all(root.path().join(folder)).expect("create a folder");
        }
        for (file, text) in [
            ("checkout/pyproject.toml", "[project]\nname = \"gobby\"\n"),
            ("checkout/web/package.json", "{}"),
            ("elsewhere/package.json", "{}"),
        ] {
            std::fs::write(root.path().join(file), text).expect("write a file");
        }
        let free = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("bind");
        let fixture = Self {
            npm: Npm::new(),
            root,
            cwd: "checkout",
            backend: RouteBackend::Native,
            port: free.local_addr().expect("an address").port(),
        };
        fixture.bind_host("127.0.0.1");
        fixture
    }

    fn path(&self, below: &str) -> PathBuf {
        self.root.path().join(below)
    }

    fn pid_file(&self) -> PathBuf {
        self.path("home/ui.pid")
    }

    /// Write the home's bootstrap.yaml, with `host` as YAML has it.
    fn bind_host(&self, host: &str) {
        let port = self.port;
        self.bootstrap(&format!(
            "bind_host: {host}\ndaemon_port: {DAEMON_PORT}\nwebsocket_port: {WS_PORT}\n\
             ui_port: {port}\nfront_door: {{tls: {{mode: self-signed}}}}\n"
        ));
    }

    fn bootstrap(&self, text: &str) {
        let path = self.path("home/bootstrap.yaml");
        std::fs::write(&path, text).expect("write bootstrap.yaml");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("bootstrap.yaml is the owner's");
    }

    /// Have `npm <verb>` run `body` as its last part.
    fn body(&self, verb: &str, body: &str) {
        std::fs::write(self.npm.path(&format!("{verb}.body")), body).expect("write a body");
    }

    /// Have the next start install first, with `body` as the install's last part.
    fn needs_install(&self, body: &str) {
        std::fs::remove_dir(self.path("checkout/web/node_modules")).expect("remove node_modules");
        self.body("install", body);
    }

    fn environment(&self) -> Environment {
        let path = format!("{}:/usr/bin:/bin", self.npm.0.path().display());
        Environment::from([
            ("PATH".into(), path.into()),
            ("HOME".into(), self.root.path().into()),
            ("KEPT".into(), "as it is".into()),
        ])
    }

    /// The daemon's one UI family and its context, after the family's start hook.
    async fn daemon(&self, values: Value) -> Daemon {
        let Value::Object(values) = values else {
            panic!("active values are an object");
        };
        self.daemon_with_epoch(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(values),
        })
        .await
    }

    async fn daemon_with_epoch(&self, epoch: ConfigEpoch) -> Daemon {
        let (config_publisher, config) = config_channel(epoch);
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: self.path("home"),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::new(),
        });
        let family: &'static UiFamily = Box::leak(Box::new(UiFamily::with(Surroundings {
            environment: self.environment(),
            cwd: Some(self.path(self.cwd)),
        })));
        let entries: Vec<ActivationEntry<FrontDoorState>> = vec![ActivationEntry {
            family,
            backend: self.backend,
        }];
        let started = start_families(&entries, &ctx, FAMILY_STOP_BUDGET)
            .await
            .expect("the start hook does not fail the daemon");
        Daemon {
            entries,
            ctx,
            degraded: started.ordinary,
        }
    }

    /// A daemon whose UI is on, in dev mode.
    async fn dev_daemon(&self) -> Daemon {
        self.daemon(json!({"ui.enabled": true, "ui.mode": "dev"}))
            .await
    }

    /// The first argument of each `npm` call.
    fn calls(&self) -> Vec<String> {
        self.npm.lines("calls")
    }

    /// The pid that `ui.pid` names.
    fn recorded_pid(&self) -> Option<u32> {
        let record = std::fs::read(self.pid_file()).ok()?;
        let record: Value = serde_json::from_slice(&record).ok()?;
        record["pid"].as_u64()?.try_into().ok()
    }

    /// Wait until `ui.pid` names the `npm` that was called last, and return its pid.
    async fn started(&self) -> u32 {
        reached("Vite runs and ui.pid names it", || {
            let last = self.npm.ids("leaders").last().copied();
            last.is_some() && last == self.recorded_pid()
        })
        .await;
        self.recorded_pid().expect("ui.pid names a pid")
    }

    fn left(&self) -> Left {
        let running = |name: &str, check: fn(u32) -> bool| {
            let mut ids = self.npm.ids(name);
            ids.retain(|&id| check(id));
            ids
        };
        Left {
            processes: running("pids", table::is_alive),
            groups: running("leaders", group_has_a_member),
            pid_file: self.pid_file().is_file(),
        }
    }
}

/// The calls the daemon makes for one lease.
struct Daemon {
    entries: Vec<ActivationEntry<FrontDoorState>>,
    ctx: FamilyContext,
    /// What the start hook reported.
    degraded: Vec<OrdinaryFailure>,
}

impl Daemon {
    async fn activate(&self) -> Vec<OrdinaryFailure> {
        let activation = activate_families(&self.entries, &self.ctx, FAMILY_STOP_BUDGET);
        tokio::time::timeout(LIMIT, activation)
            .await
            .expect("activate returns while the start goes on")
            .expect("activate does not fail the daemon")
            .ordinary
    }

    /// Deactivate with the daemon's budget, and return what the phase reported.
    async fn deactivate(&self) -> Vec<String> {
        self.deactivate_by(StopMode::Stop, Instant::now() + FAMILY_STOP_BUDGET)
            .await
    }

    async fn deactivate_by(&self, mode: StopMode, deadline: Instant) -> Vec<String> {
        let failures = deactivate_families(&self.entries, mode, deadline).await;
        failures
            .into_iter()
            .map(|failure| failure.message)
            .collect()
    }

    /// Deactivate in a phase whose deadline has passed, which looks at the hook once and then
    /// drops it. The deadline is far enough back for the runtime's clock to be past it.
    async fn cut_off(&self) -> Vec<String> {
        self.deactivate_by(StopMode::Stop, Instant::now() - Duration::from_secs(1))
            .await
    }
}

/// Wait until `condition` holds.
async fn reached(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !condition() {
        assert!(Instant::now() < deadline, "not within {LIMIT:?}: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// How many tasks go on that were started on the test's runtime, which runs no others than the
/// family's.
fn tasks_left() -> usize {
    let runtime = tokio::runtime::Handle::current();
    runtime.metrics().num_alive_tasks()
}

/// Wait until a stopped start has come to its end, so that whatever it still does is done.
async fn start_is_over() {
    reached("the start comes to its end", || tasks_left() == 0).await;
}

fn make_pipe(path: &Path) {
    let name = CString::new(path.as_os_str().as_bytes()).expect("a path without NUL");
    // SAFETY: `name` ends with NUL and lives through the call.
    let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(made, 0, "mkfifo: {}", io::Error::last_os_error());
}

/// `path` without waiting for another process to open it.
fn open_now(path: &Path, read: bool, write: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(read)
        .write(write)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// A named pipe as `ui.pid`. A start first reads that file, to stop a previous server, and this
/// holds it there, where no child exists yet and where it cannot be ended. Dropping this lets it
/// go on with a record that names no server.
struct HeldAtPidFile {
    path: PathBuf,
    writer: Option<File>,
}

impl HeldAtPidFile {
    fn new(fixture: &Fixture) -> Self {
        let path = fixture.pid_file();
        make_pipe(&path);
        Self { path, writer: None }
    }

    /// Wait until a start reads the file. A pipe can be opened to write only then.
    async fn reached(&mut self) {
        reached("the start reads ui.pid", || {
            self.writer = open_now(&self.path, false, true).ok();
            self.writer.is_some()
        })
        .await;
    }
}

impl Drop for HeldAtPidFile {
    fn drop(&mut self) {
        let writer = self.writer.take();
        let writer = writer.or_else(|| open_now(&self.path, true, true).ok());
        // Whoever reads from here on finds no file, so none waits for a writer.
        let _ = std::fs::remove_file(&self.path);
        if let Some(mut writer) = writer {
            let _ = writer.write_all(b"no record");
        }
    }
}

/// A named pipe as `ui.log`. Opening the log and starting Vite are one step, and this holds it
/// in between the two.
struct HeldAtLog {
    folder: PathBuf,
    entered: PathBuf,
    reader: Option<File>,
}

impl HeldAtLog {
    fn new(fixture: &Fixture) -> Self {
        let folder = fixture.path("pipe");
        std::fs::create_dir(&folder).expect("create the log's folder");
        make_pipe(&folder.join("ui.log"));
        Self {
            folder,
            entered: fixture.path("entered"),
            reader: None,
        }
    }

    /// The log's folder by a path through one that is missing. The step creates what is missing
    /// on the way to the log, and then waits for a reader of the pipe.
    fn logging_dir(&self) -> PathBuf {
        self.entered.join("..").join("pipe")
    }

    async fn reached(&self) {
        reached("the start opens the log", || self.entered.is_dir()).await;
    }

    /// Let the step go on.
    fn release(&mut self) {
        let log = self.folder.join("ui.log");
        self.reader = Some(open_now(&log, true, false).expect("open the pipe"));
    }

    /// Whether no process has the log open any more. Vite and all it starts do from the first
    /// moment, before one of them can say its pid.
    fn is_closed(&mut self) -> bool {
        let reader = self.reader.as_mut().expect("released");
        let mut chunk = [0; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return false,
                Err(error) => panic!("read the log: {error}"),
            }
        }
    }
}

impl Drop for HeldAtLog {
    fn drop(&mut self) {
        if self.reader.is_none() {
            let _ = open_now(&self.folder.join("ui.log"), true, true);
        }
    }
}

/// `_maybe_start_ui_dev_server` (`src/gobby/runner_lifecycle_subsystems.py:610-634`) starts Vite
/// with the bootstrap ports, in the web folder of the checkout, and `spawn_ui_server`
/// (`src/gobby/cli/utils_ui.py:304-339`) records it.
#[tokio::test]
async fn activate_dev_spawns_with_config_host_port() {
    let fixture = Fixture::new();
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    let pid = fixture.started().await;

    let recorded = |what: &str| {
        std::fs::read_to_string(fixture.npm.path(what)).expect("npm recorded its call")
    };
    let port = fixture.port;
    assert_eq!(
        recorded("run.args"),
        format!("run\ndev\n--\n--host\nlocalhost\n--port\n{port}\n")
    );
    let web = fixture.path("checkout/web").canonicalize().expect("web");
    assert_eq!(recorded("run.cwd"), format!("{}\n", web.display()));
    let environment: Environment = recorded("run.env")
        .split_terminator('\0')
        .filter_map(|variable| variable.split_once('='))
        // What a shell sets for itself.
        .filter(|(name, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(name))
        .map(|(name, value)| (name.into(), value.into()))
        .collect();
    let mut expected = fixture.environment();
    for (name, value) in [
        ("GOBBY_DAEMON_PORT", "61001"),
        ("GOBBY_WS_PORT", "61002"),
        ("GOBBY_UI_HOST", "localhost"),
    ] {
        expected.insert(name.into(), value.into());
    }
    assert_eq!(environment, expected);
    let record = std::fs::read(fixture.pid_file()).expect("ui.pid");
    let record: Value = serde_json::from_slice(&record).expect("ui.pid is JSON");
    assert_eq!(
        record,
        json!({"pid": pid, "started_at": table::start_time(pid)})
    );
    assert!(fixture.path("home/logs/ui.log").is_file());

    daemon.deactivate().await;
}

/// `effective_ui_host` (`src/gobby/config/ui.py:21-29`) over the bind host as bootstrap stores
/// it, which is a loopback host without its brackets (`src/gobby/config/bootstrap.py:244`).
#[tokio::test]
async fn vite_listens_where_the_daemon_is_reachable() {
    let mut hosts = Vec::new();
    for (bind_host, ui_host) in [
        ("127.0.0.1", "localhost"),
        ("\"[::1]\"", "localhost"),
        ("192.0.2.7", "localhost"),
        ("192.0.2.7", "127.0.0.9"),
    ] {
        let fixture = Fixture::new();
        fixture.bind_host(bind_host);
        let values = json!({"ui.enabled": true, "ui.mode": "dev", "ui.host": ui_host});
        let daemon = fixture.daemon(values).await;
        daemon.activate().await;
        reached("Vite is started", || fixture.calls() == ["run"]).await;
        daemon.deactivate().await;
        hosts.push(fixture.npm.lines("run.args")[4].clone());
    }

    assert_eq!(hosts, ["localhost", "localhost", "192.0.2.7", "127.0.0.9"]);
}

/// The `npm` calls of one activation, in a daemon that runs in `cwd`.
async fn calls_after_activate(
    backend: RouteBackend,
    cwd: &'static str,
    values: Value,
) -> Vec<String> {
    let fixture = Fixture {
        backend,
        cwd,
        ..Fixture::new()
    };
    let daemon = fixture.daemon(values).await;
    daemon.activate().await;
    reached("the start calls npm or is over", || {
        !fixture.calls().is_empty() || tasks_left() == 0
    })
    .await;
    let calls = fixture.calls();
    daemon.deactivate().await;
    calls
}

/// The guards of `_maybe_start_ui_dev_server` (`src/gobby/runner_lifecycle_subsystems.py:611-622`,
/// `:643-644`) over `resolve_ui_mode` (`src/gobby/cli/ui_mode.py:31-51`).
#[tokio::test]
async fn starts_in_effective_dev_mode_only() {
    let mut started = Vec::new();
    for (cwd, values) in [
        ("checkout", json!({"ui.enabled": true, "ui.mode": "dev"})),
        ("checkout", json!({"ui.enabled": true, "ui.mode": "auto"})),
        ("checkout", json!({"ui.enabled": true})),
        (
            "plain",
            json!({"ui.enabled": true, "ui.web_dir": "~/elsewhere"}),
        ),
        ("checkout", json!({"ui.enabled": false, "ui.mode": "dev"})),
        ("checkout", json!({"ui.mode": "dev"})),
        (
            "checkout",
            json!({"ui.enabled": true, "ui.mode": "production"}),
        ),
        ("plain", json!({"ui.enabled": true, "ui.mode": "auto"})),
        ("plain", json!({"ui.enabled": true, "ui.mode": "dev"})),
        ("checkout", json!({})),
    ] {
        let name = format!("{cwd} {values}");
        let calls = calls_after_activate(RouteBackend::Native, cwd, values).await;
        started.push((name, calls == ["run"], calls.is_empty()));
    }

    let wrong: Vec<_> = started
        .into_iter()
        .enumerate()
        .filter(|(row, (_, ran, nothing))| (*ran, *nothing) != (*row < 4, *row >= 4))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn unpublished_epoch_skips_start_until_the_next_lease() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon_with_epoch(ConfigEpoch::unpublished()).await;
    daemon.activate().await;
    let Value::Object(values) = json!({"ui.enabled": true, "ui.mode": "dev"}) else {
        unreachable!("the test configuration is an object");
    };
    daemon
        .ctx
        .config_publisher()
        .reload(|| async {
            Ok::<_, std::convert::Infallible>(ConfigEpoch {
                revision: 1,
                active_values: Arc::new(values),
            })
        })
        .await
        .expect("publish the next configuration epoch");
    start_is_over().await;
    let first_lease = fixture.calls();
    daemon.deactivate().await;

    daemon.activate().await;
    reached("the next lease calls npm or the start is over", || {
        !fixture.calls().is_empty() || tasks_left() == 0
    })
    .await;
    let next_lease = fixture.calls();
    daemon.deactivate().await;

    assert!(first_lease.is_empty(), "the first lease started Vite");
    assert_eq!(next_lease, ["run"]);
}

/// The Python worker starts Vite while it serves the UI, which it does on a proxied route and
/// beside a compared one. A second Vite would fight it for the port and for `ui.pid`.
#[tokio::test]
async fn starts_on_a_native_route_only() {
    let mut calls = Vec::new();
    for backend in [
        RouteBackend::Proxy,
        RouteBackend::Compare,
        RouteBackend::Native,
    ] {
        let values = json!({"ui.enabled": true, "ui.mode": "dev"});
        calls.push(calls_after_activate(backend, "checkout", values).await);
    }

    assert_eq!(calls, [vec![], vec![], vec!["run".to_owned()]]);
}

/// The family waits in the daemon's registry with its route left to Python.
#[test]
fn registered_with_a_proxied_route() {
    let routes: Vec<_> = activation_plan(FAMILIES, &BTreeMap::new())
        .into_iter()
        .filter(|entry| entry.family.name() == "ui")
        .map(|entry| entry.backend)
        .collect();

    assert_eq!(routes, [RouteBackend::Proxy]);
}

/// Python waits for the start in its own (`src/gobby/runner_lifecycle_subsystems.py:626-633`).
/// The daemon serves in the meantime. This start cannot get to its first child before `activate`
/// has returned.
#[tokio::test]
async fn activate_returns_before_spawn_completes() {
    let fixture = Fixture::new();
    let mut held = HeldAtPidFile::new(&fixture);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    held.reached().await;
    assert!(fixture.calls().is_empty(), "{:?}", fixture.calls());

    drop(held);
    fixture.started().await;
    assert_eq!(fixture.calls(), ["run"]);

    daemon.deactivate().await;
}

/// Unlike Python, which sends SIGTERM and gives Vite 5 s (`src/gobby/cli/utils_ui.py:400-426`),
/// the stop kills the whole group at once. It returns once every process is gone and waited for,
/// and `ui.pid` with them.
#[tokio::test]
async fn term_ignoring_vite_gone_at_return() {
    for mode in [StopMode::Stop, StopMode::Drain] {
        let fixture = Fixture::new();
        fixture.body("run", STUBBORN);
        let daemon = fixture.dev_daemon().await;
        daemon.activate().await;
        let pid = fixture.started().await;
        reached("npm's child runs", || fixture.npm.ids("pids").len() == 2).await;
        assert_eq!(
            fixture.left(),
            Left {
                processes: fixture.npm.ids("pids"),
                groups: vec![pid],
                pid_file: true,
            }
        );

        let deadline = Instant::now() + FAMILY_STOP_BUDGET;
        let failures = daemon.deactivate_by(mode, deadline).await;
        let left = fixture.left();

        assert_eq!((failures, left), (Vec::new(), Left::default()), "{mode:?}");
        assert_eq!(fixture.npm.lines("signals"), Vec::<String>::new());
    }
}

/// The install leads a group of its own, and a stop ends it in the same way. The start then goes
/// no further: it neither opens the log nor starts Vite.
#[tokio::test]
async fn stop_during_install_leaves_no_install_child() {
    let fixture = Fixture::new();
    fixture.needs_install(STUBBORN);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    reached("the install and its child run", || {
        fixture.npm.ids("pids").len() == 2
    })
    .await;

    let failures = daemon.deactivate().await;
    let left = fixture.left();

    assert_eq!((failures, left), (Vec::new(), Left::default()));
    start_is_over().await;
    assert_eq!(fixture.calls(), ["install"]);
    assert!(!fixture.path("home/logs").exists(), "the log was opened");
    assert_eq!(fixture.left(), Left::default());
}

/// A stop that comes while the start looks for a previous server finds no child, and does not
/// wait for that look, which can take longer than the whole phase. The start registers nothing
/// when it comes to its first child.
#[tokio::test]
async fn cancelled_start_race_registers_nothing() {
    let fixture = Fixture::new();
    fixture.needs_install("");
    let mut held = HeldAtPidFile::new(&fixture);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    held.reached().await;

    let failures = daemon.deactivate().await;
    let left = fixture.left();

    assert_eq!((failures, left), (Vec::new(), Left::default()));
    drop(held);
    start_is_over().await;
    assert!(fixture.calls().is_empty(), "{:?}", fixture.calls());
    assert!(!fixture.path("home/logs").exists(), "the log was opened");
    assert_eq!(fixture.left(), Left::default());
}

/// The next lease's start does not bring back one that was stopped before its first child.
#[tokio::test]
async fn stopped_start_stays_stopped_after_the_next_activate() {
    let fixture = Fixture::new();
    let mut held = HeldAtPidFile::new(&fixture);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    held.reached().await;
    let failures = daemon.deactivate().await;
    daemon.activate().await;
    assert_eq!(failures, Vec::<String>::new());

    drop(held);
    fixture.started().await;
    assert_eq!(fixture.calls(), ["run"]);

    let failures = daemon.deactivate().await;
    let left = fixture.left();
    assert_eq!((failures, left), (Vec::new(), Left::default()));
}

/// A Vite is recorded once it has run for a second (`src/gobby/cli/utils_ui.py:328-339`). One
/// that is stopped before that is never recorded.
#[tokio::test]
async fn no_pid_or_log_written_after_stop() {
    let fixture = Fixture::new();
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    reached("Vite is started", || fixture.calls() == ["run"]).await;

    let failures = daemon.deactivate().await;
    let left = fixture.left();

    assert_eq!((failures, left), (Vec::new(), Left::default()));
    let log = fixture.path("home/logs/ui.log");
    let written = std::fs::read(&log).expect("the start opened the log");
    start_is_over().await;
    assert_eq!(fixture.left(), Left::default());
    assert_eq!(std::fs::read(&log).expect("ui.log"), written);
}

/// A stop that comes while the step that starts Vite is under way waits for that step, and then
/// ends the Vite it started. The step blocks its thread, so the stop needs another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_in_spawn_registration_window_leaves_no_child() {
    let fixture = Fixture::new();
    let mut held = HeldAtLog::new(&fixture);
    let values = json!({
        "ui.enabled": true,
        "ui.mode": "dev",
        "logging.dir": held.logging_dir().to_str().expect("a UTF-8 path"),
    });
    let daemon = Arc::new(fixture.daemon(values).await);
    daemon.activate().await;
    held.reached().await;
    let stopping = Arc::clone(&daemon);
    let mut stop = tokio::spawn(async move { stopping.deactivate().await });
    let early = tokio::time::timeout(Duration::from_millis(300), &mut stop).await;
    assert!(early.is_err(), "returned while Vite was being started");

    held.release();
    let failures = stop.await.expect("the stop does not panic");
    let closed = held.is_closed();
    let left = fixture.left();

    assert_eq!((failures, left), (Vec::new(), Left::default()));
    assert!(closed, "a process of Vite's still has the log open");
    start_is_over().await;
    assert_eq!(fixture.left(), Left::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cutoff_while_opening_the_log_never_starts_vite() {
    let fixture = Fixture::new();
    let mut held = HeldAtLog::new(&fixture);
    let daemon = Arc::new(
        fixture
            .daemon(json!({
                "ui.enabled": true,
                "ui.mode": "dev",
                "logging.dir": held.logging_dir().to_str().expect("a UTF-8 path"),
            }))
            .await,
    );
    daemon.activate().await;
    held.reached().await;
    let stopping = Arc::clone(&daemon);
    let mut stop = tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_millis(100);
        stopping.deactivate_by(StopMode::Stop, deadline).await
    });
    let before_release = tokio::time::timeout(Duration::from_secs(3), &mut stop).await;
    let at_cutoff = fixture.left();
    held.release();

    let failures = match before_release {
        Ok(result) => result.expect("the stop does not panic"),
        Err(_) => {
            stop.await.expect("the stop does not panic");
            panic!("the stop deadline waited for the log to open");
        }
    };
    start_is_over().await;
    assert_eq!(failures, [CUT_OFF]);
    assert_eq!(at_cutoff, Left::default());
    assert!(fixture.calls().is_empty(), "late startup called npm");
    assert_eq!(fixture.left(), Left::default());
}

/// A stop that the phase's deadline cuts off has killed the group, but has not seen it gone, so
/// it keeps `ui.pid`. Nothing removes the file later either, because the next lease's server may
/// be in it by then. That lease's start finds the recorded one gone and takes its place.
#[tokio::test]
async fn cutoff_keeps_pid_record_and_reports_deadline() {
    let fixture = Fixture::new();
    fixture.body("run", STUBBORN);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    let first = fixture.started().await;
    reached("npm's child runs", || fixture.npm.ids("pids").len() == 2).await;
    let record = std::fs::read(fixture.pid_file()).expect("ui.pid");

    let failures = daemon.cut_off().await;
    let kept = std::fs::read(fixture.pid_file()).ok();

    assert_eq!(failures, [CUT_OFF]);
    assert_eq!(kept.as_ref(), Some(&record), "at the return");
    // The kill is sent, and nobody has waited for what it ends. `running` is still there, so
    // nothing else can have ended it.
    let killed = Left {
        pid_file: true,
        ..Left::default()
    };
    reached("the group is killed", || fixture.left() == killed).await;
    start_is_over().await;
    let kept = std::fs::read(fixture.pid_file()).ok();
    assert_eq!(kept.as_ref(), Some(&record), "after the group was gone");

    daemon.activate().await;
    reached("the next lease moves past the retained PID", || {
        fixture.recorded_pid() != Some(first)
    })
    .await;
    let second = fixture.started().await;
    assert_ne!(second, first);
    daemon.deactivate().await;
    assert_eq!(fixture.left(), Left::default());
}

/// A cut-off stop kills an install too, and the start goes no further.
#[tokio::test]
async fn cutoff_during_install_kills_the_install() {
    let fixture = Fixture::new();
    fixture.needs_install(STUBBORN);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    reached("the install and its child run", || {
        fixture.npm.ids("pids").len() == 2
    })
    .await;

    let failures = daemon.cut_off().await;

    assert_eq!(failures, [CUT_OFF]);
    reached("the group is killed", || fixture.left() == Left::default()).await;
    start_is_over().await;
    assert_eq!(fixture.calls(), ["install"]);
    assert_eq!(fixture.left(), Left::default());
}

/// A Vite that ends by itself is waited for, and `ui.pid` goes after its last process. Python
/// leaves the file to its next stop.
#[tokio::test]
async fn pid_file_removed_on_reap() {
    let fixture = Fixture::new();
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    fixture.started().await;

    fixture.npm.end();
    reached("ui.pid is removed", || !fixture.pid_file().exists()).await;
    assert_eq!(fixture.left(), Left::default());

    assert_eq!(daemon.deactivate().await, Vec::<String>::new());
}

/// An activation beside a running Vite leaves it alone. A second start would go on as a task of
/// its own until it ends the first Vite or calls `npm` again.
#[tokio::test]
async fn second_activate_starts_no_second_child() {
    let fixture = Fixture::new();
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    let pid = fixture.started().await;
    let before = tasks_left();

    daemon.activate().await;
    reached("a second start is over or calls npm", || {
        tasks_left() <= before || fixture.calls().len() > 1
    })
    .await;
    assert_eq!(fixture.calls(), ["run"]);
    assert_eq!(
        fixture.left(),
        Left {
            processes: vec![pid],
            groups: vec![pid],
            pid_file: true,
        }
    );

    daemon.deactivate().await;
    assert_eq!(fixture.left(), Left::default());
}

/// A lease can be lost and taken again in one process.
#[tokio::test]
async fn no_duplicate_child_on_reactivate() {
    let fixture = Fixture::new();
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    let first = fixture.started().await;
    daemon.deactivate().await;
    daemon.activate().await;
    let second = fixture.started().await;

    assert_ne!(first, second);
    assert_eq!(fixture.calls(), ["run", "run"]);
    assert_eq!(
        fixture.left(),
        Left {
            processes: vec![second],
            groups: vec![second],
            pid_file: true,
        }
    );

    daemon.deactivate().await;
    assert_eq!(fixture.left(), Left::default());
}

/// A failed start ends what it had started and leaves no record. It fails neither the stop nor
/// the next start.
#[tokio::test]
async fn failed_start_cleans_pid_and_child() {
    let fixture = Fixture::new();
    fixture.body("run", EXITS_BEFORE_ITS_CHILD);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    reached("npm and its child ran", || {
        fixture.npm.ids("pids").len() == 2
    })
    .await;
    start_is_over().await;
    reached("the child is ended", || fixture.left() == Left::default()).await;

    assert_eq!(daemon.deactivate().await, Vec::<String>::new());
    std::fs::remove_file(fixture.npm.path("run.body")).expect("remove the body");
    daemon.activate().await;
    fixture.started().await;
    assert_eq!(fixture.calls(), ["run", "run"]);

    daemon.deactivate().await;
}

/// A home whose bootstrap file cannot be read names no ports to start Vite on. The family is
/// marked, and the daemon goes on without it.
#[tokio::test]
async fn unreadable_bootstrap_starts_nothing_and_is_reported() {
    let fixture = Fixture::new();
    fixture.bootstrap("- a list\n");
    let daemon = fixture.dev_daemon().await;
    let activated = daemon.activate().await;
    start_is_over().await;

    let families: Vec<_> = daemon
        .degraded
        .iter()
        .chain(&activated)
        .map(|failure| failure.family)
        .collect();
    assert_eq!(families, ["ui"]);
    assert_eq!(fixture.calls(), Vec::<String>::new());
}

/// The unwind of a failed activation also stops families that were never activated
/// (`RouteFamily::deactivate`). Then `ui.pid` may be Python's, and it is left alone.
#[tokio::test]
async fn stop_without_a_start_leaves_the_pid_file() {
    let fixture = Fixture::new();
    std::fs::write(fixture.pid_file(), "another's").expect("write ui.pid");
    let daemon = fixture.dev_daemon().await;
    let failures = daemon.deactivate().await;
    let kept = std::fs::read_to_string(fixture.pid_file()).ok();
    assert_eq!((failures, kept.as_deref()), (Vec::new(), Some("another's")));

    daemon.activate().await;
    fixture.started().await;
    daemon.deactivate().await;
    assert_eq!(fixture.left(), Left::default());
}

/// A web UI server that an earlier daemon left: a shell whose command line names Vite. It runs
/// until its stdin closes. Dropping this ends it.
struct Previous(Child);

impl Previous {
    /// Start it in `folder` and name it in `ui.pid`.
    async fn start(fixture: &Fixture, folder: &str) -> Self {
        let cwd = fixture.path(folder).canonicalize().expect("fixture folder");
        let process = Command::new("sh")
            .args(["-c", "read -r _; exit 0", "vite"])
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sh starts");
        let pid = process.id();
        let previous = Self(process);
        reached("the previous Vite identity is visible", || {
            let observed_cwd = table::cwd(pid).and_then(|path| path.canonicalize().ok());
            table::is_alive(pid)
                && table::start_time(pid).is_some()
                && table::cmdline(pid).is_some_and(|args| args.iter().any(|arg| arg == "vite"))
                && observed_cwd.as_ref() == Some(&cwd)
        })
        .await;
        let started_at = table::start_time(pid).expect("the prior fixture still has a start time");
        let record = json!({"pid": pid, "started_at": started_at});
        std::fs::write(fixture.pid_file(), record.to_string()).expect("write ui.pid");
        previous
    }

    fn has_ended(&mut self) -> bool {
        self.0.try_wait().expect("our own child").is_some()
    }
}

impl Drop for Previous {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn stopped_start_leaves_the_previous_server_and_its_record() {
    let fixture = Fixture::new();
    let mut previous = Previous::start(&fixture, "checkout/web").await;
    let record = std::fs::read(fixture.pid_file()).expect("read the previous PID record");
    std::fs::remove_file(fixture.pid_file()).expect("replace the PID record with a pipe");
    let mut held = HeldAtPidFile::new(&fixture);
    let daemon = fixture.dev_daemon().await;
    daemon.activate().await;
    held.reached().await;

    let failures = daemon.deactivate().await;
    let mut writer = held.writer.take().expect("startup opened the PID pipe");
    std::fs::remove_file(fixture.pid_file()).expect("unlink the open pipe");
    drop(held);
    std::fs::write(fixture.pid_file(), &record).expect("restore the previous PID record");
    writer.write_all(&record).expect("release the old PID read");
    drop(writer);
    start_is_over().await;

    let observed = (
        failures,
        !previous.has_ended(),
        std::fs::read(fixture.pid_file()).ok(),
    );
    assert_eq!(observed, (Vec::new(), true, Some(record)));
}

/// Python starts Vite in `ui.web_dir`, but looks for the folder of a previous server without the
/// configuration (`src/gobby/cli/utils_ui.py:378`). So it stops one in the checkout's web folder,
/// and refuses one in the configured folder.
#[tokio::test]
async fn previous_server_is_looked_for_without_the_configured_folder() {
    let mut seen = Vec::new();
    for folder in ["checkout/web", "elsewhere"] {
        let fixture = Fixture::new();
        let mut previous = Previous::start(&fixture, folder).await;
        let values = json!({"ui.enabled": true, "ui.mode": "dev", "ui.web_dir": "~/elsewhere"});
        let daemon = fixture.daemon(values).await;
        daemon.activate().await;
        fixture.started().await;
        let elsewhere = fixture.path("elsewhere").canonicalize().expect("elsewhere");
        let started_there = fixture.npm.lines("run.cwd") == [elsewhere.display().to_string()];
        seen.push((folder, previous.has_ended(), started_there));
        daemon.deactivate().await;
    }

    assert_eq!(
        seen,
        [("checkout/web", true, true), ("elsewhere", false, true)]
    );
}
