//! Plan 1.2.3-1.2.5, at the end: supervision of a server's process group and its stderr log.
//!
//! Plan 1.2.1-1.2.2: the environment a stdio server is launched with, against Python's stdio
//! transport (`src/gobby/mcp_proxy/transports/stdio.py`), its runtime hooks
//! (`mcp_proxy/bundled.py`), its `${VAR}` rules (`utils/env.py::expand_env_variables`) and the MCP
//! SDK's inherited variables.
//!
//! The pool tests read a launched server's real environment, so their assertions are value-free:
//! a failure names what differed, never a variable's value or the server's reply. The helper
//! tests build every expectation from a synthetic `Host` (its environment, home and filesystem
//! root), so their values are test literals and no answer depends on the runner.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

use gobby_daemon::mcp_client::launch_env::{Host, expand, prepare, runtime_args};
use gobby_daemon::mcp_client::{
    McpError, McpErrorCode, McpOp, McpReply, McpRequest, Pool, PoolConfig, ServerSpec, Transport,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const FIXTURE: &str = env!("CARGO_BIN_EXE_gdaemon-mcp-fixture");
const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");

fn fixture_dir() -> TempDir {
    let base = fs::canonicalize(std::env::temp_dir()).expect("resolve the system temporary root");
    tempfile::tempdir_in(base).expect("create a private fixture directory")
}

/// The production policy with no connect retry, the daemon binary as watchdog host (a test
/// binary cannot host it) and the server log in `dir`.
fn one_shot_config(dir: &Path) -> PoolConfig {
    PoolConfig {
        connect_retry_delays: Vec::new(),
        watchdog_host: GDAEMON.into(),
        server_log: dir.join("mcp-servers.log"),
        ..PoolConfig::default()
    }
}

fn spec(id: &str, command: &str, env: &[(&str, &str)]) -> ServerSpec {
    ServerSpec {
        id: id.to_owned(),
        transport: Transport::Stdio,
        command: Some(command.to_owned()),
        args: Vec::new(),
        env: env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
        runtime_hook: None,
        runtime_launch: None,
        url: None,
        headers: BTreeMap::new(),
        connect_timeout_ms: 30_000,
    }
}

fn getenv(server: &ServerSpec, name: &str) -> McpRequest {
    McpRequest {
        call_id: format!("getenv-{name}"),
        op: McpOp::CallTool,
        server: server.clone(),
        tool: Some("getenv".to_owned()),
        arguments: json!({ "name": name }).as_object().cloned(),
        uri: None,
        timeout_ms: 60_000,
    }
}

/// The value the launched server sees for `name`, or `None`. Fails without printing it.
async fn seen(pool: &Pool, server: &ServerSpec, name: &str) -> Option<String> {
    let McpReply::Ok { result, .. } = pool.request(getenv(server, name)).await else {
        panic!("a getenv call failed");
    };
    let text = result["content"][0]["text"]
        .as_str()
        .expect("getenv answers text");
    let value: Value = serde_json::from_str(text).expect("getenv answers JSON");
    value["value"].as_str().map(str::to_owned)
}

/// A stdio server is asked for the modern protocol first. One that does not know the question is
/// initialized on the same process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stdio_server_is_probed_before_it_is_initialized() {
    for (id, legacy, expected) in [
        ("modern", None, "discover\n"),
        ("legacy", Some("1"), "discover\ninitialized\n"),
    ] {
        let dir = fixture_dir();
        let record = dir.path().display().to_string();
        let mut env = vec![("GDAEMON_MCP_FIXTURE_DIR", record.as_str())];
        env.extend(legacy.map(|value| ("GDAEMON_MCP_FIXTURE_LEGACY", value)));
        let server = spec(id, FIXTURE, &env);
        let pool = Pool::new(one_shot_config(dir.path()));

        let answered = seen(&pool, &server, "GDAEMON_MCP_FIXTURE_DIR").await;
        pool.shutdown().await;

        assert_eq!(answered.as_deref(), Some(record.as_str()), "{id}");
        let recorded = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap_or_default();
        assert_eq!(recorded("handshake"), expected, "{id}");
        assert_eq!(recorded("launches"), "launch\n", "{id}: one process");
    }
}

/// The spec env is expanded, the SDK's inherited variables come from the daemon with the spec
/// env over them, and no other daemon variable reaches the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_launches_with_the_prepared_environment() {
    let dir = fixture_dir();
    let home = dir.path().join("spec-home").display().to_string();
    let server = spec(
        "prepared-env",
        FIXTURE,
        &[
            ("GDAEMON_MCP_FIXTURE_DIR", &dir.path().display().to_string()),
            ("PROBE", "${GDAEMON_MCP_STDIO_TEST_UNSET:-expanded}"),
            ("HOME", &home),
        ],
    );
    let daemon_path = std::env::var("PATH").ok();
    assert!(daemon_path.is_some(), "the test process has a PATH");
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "the test process has a variable the server must not see"
    );

    let pool = Pool::new(PoolConfig {
        watchdog_host: GDAEMON.into(),
        server_log: dir.path().join("mcp-servers.log"),
        ..PoolConfig::default()
    });
    let probe = seen(&pool, &server, "PROBE").await;
    let path = seen(&pool, &server, "PATH").await;
    let spec_home = seen(&pool, &server, "HOME").await;
    let manifest = seen(&pool, &server, "CARGO_MANIFEST_DIR").await;
    pool.shutdown().await;

    assert!(
        probe.as_deref() == Some("expanded"),
        "a spec env ${{VAR:-default}} expands to its default"
    );
    assert!(path == daemon_path, "the server inherits the daemon's PATH");
    assert!(
        spec_home.as_deref() == Some(home.as_str()),
        "the spec env wins over an inherited variable"
    );
    assert!(manifest.is_none(), "no other daemon variable is inherited");
}

/// The command is never expanded: a placeholder whose default names the fixture stays
/// literal, so the launch fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_command_is_never_expanded() {
    let command = format!("${{GDAEMON_MCP_STDIO_TEST_UNSET:-{FIXTURE}}}");
    let server = spec("literal-command", &command, &[]);
    let dir = fixture_dir();
    let pool = Pool::new(one_shot_config(dir.path()));
    let reply = pool.request(getenv(&server, "PATH")).await;
    pool.shutdown().await;
    assert!(
        matches!(
            reply,
            McpReply::Err(McpError {
                code: McpErrorCode::ConnectFailed,
                ..
            })
        ),
        "a placeholder command is launched literally and fails to connect"
    );
}

/// A `loopback_browser` server is refused before any process starts, so a browser never runs
/// without its loopback confinement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_loopback_hook_starts_no_process() {
    let dir = fixture_dir();
    let server = ServerSpec {
        runtime_hook: Some("loopback_browser".to_owned()),
        ..spec(
            "loopback",
            FIXTURE,
            &[("GDAEMON_MCP_FIXTURE_DIR", &dir.path().display().to_string())],
        )
    };
    let pool = Pool::new(one_shot_config(dir.path()));
    let reply = pool.request(getenv(&server, "PATH")).await;
    pool.shutdown().await;
    assert!(
        matches!(
            reply,
            McpReply::Err(McpError {
                code: McpErrorCode::ConnectFailed,
                ..
            })
        ),
        "a loopback_browser server fails to connect"
    );
    assert!(
        !dir.path().join("launches").exists(),
        "no server process started"
    );
    assert!(
        !dir.path().join("mcp-servers.log").exists(),
        "a refused launch opens no server log"
    );
}

struct Tree {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
    /// `<gobby_home>/mcp`, left missing below an existing Gobby home.
    launch_root: PathBuf,
}

fn new_tree() -> Tree {
    let dir = fixture_dir();
    let root = dir.path().join("root");
    let home = dir.path().join("home");
    let gobby_home = dir.path().join("gobby");
    for path in [&root, &home, &gobby_home] {
        fs::create_dir_all(path).expect("a tree directory");
    }
    Tree {
        _dir: dir,
        root,
        home,
        launch_root: gobby_home.join("mcp"),
    }
}

fn host(tree: &Tree, env: &[(&str, &str)]) -> Host {
    Host {
        env: env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
        home: tree.home.clone(),
        root: tree.root.clone(),
        launch_root: Some(tree.launch_root.clone()),
    }
}

/// Creates an executable file at `path`, with its parents.
fn executable(path: &Path) -> String {
    fs::create_dir_all(path.parent().expect("a parent")).expect("parent directories");
    fs::write(path, "#!/bin/sh\n").expect("a candidate file");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("an executable mode");
    }
    path.display().to_string()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn launch(command: &str, args: &[&str], env: &[(&str, &str)]) -> ServerSpec {
    ServerSpec {
        args: strings(args),
        ..spec("launch", command, env)
    }
}

/// 1.2.1: `${VAR}` expansion, npx's offline preference and the inherited variables.
#[test]
fn launch_env_matches_python_rules() {
    let tree = new_tree();
    let env = host(
        &tree,
        &[
            ("SET", "value"),
            ("EMPTY", ""),
            ("NESTED", "${SET}"),
            ("PATH", "/host/bin"),
            ("HOME", "/host/home"),
            ("LOGNAME", "host-user"),
            ("SHELL", "/bin/zsh"),
            ("TERM", "() { :; }"),
            ("USER", "host-user"),
            ("PRIVATE", "never inherited"),
        ],
    );
    let lookup = |name: &str| env.env.get(name).cloned();
    for (input, expected) in [
        ("${SET}", "value"),
        ("${EMPTY}", "${EMPTY}"),
        ("${EMPTY:-fallback}", "fallback"),
        ("${UNSET}", "${UNSET}"),
        ("${UNSET:-}", ""),
        ("${UNSET:-a b}", "a b"),
        ("x${SET}y${UNSET:-z}", "xvalueyz"),
        ("${NESTED}", "${SET}"),
        ("${1BAD}", "${1BAD}"),
        ("$SET", "$SET"),
        ("${SET:-unused}", "value"),
    ] {
        assert_eq!(expand(input, lookup), expected, "expanding {input}");
    }

    let prepared = prepare(
        &launch(
            "npx",
            &["${SET}", "--flag=${UNSET:-d}"],
            &[("KEY", "${SET}"), ("PATH", "/spec/bin")],
        ),
        &env,
    )
    .expect("a prepared launch");
    assert_eq!(prepared.command, "npx", "the command is never expanded");
    assert_eq!(prepared.args, strings(&["value", "--flag=d"]));
    let expected: BTreeMap<String, String> = [
        ("HOME", "/host/home"),
        ("KEY", "value"),
        ("LOGNAME", "host-user"),
        ("PATH", "/spec/bin"),
        ("SHELL", "/bin/zsh"),
        ("USER", "host-user"),
        ("npm_config_prefer_offline", "true"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect();
    assert_eq!(
        prepared.env, expected,
        "inherited variables, a shell function skipped, spec env over them, npx offline"
    );

    let kept = prepare(
        &launch("npx", &[], &[("npm_config_prefer_offline", "false")]),
        &env,
    )
    .expect("a prepared launch");
    assert_eq!(kept.env["npm_config_prefer_offline"], "false");
    let path_npx = prepare(&launch("/usr/local/bin/npx", &[], &[]), &env).expect("a launch");
    assert!(
        !path_npx.env.contains_key("npm_config_prefer_offline"),
        "only the bare npx command prefers offline"
    );
}

/// 1.2.2: both runtime hooks, over a synthetic candidate tree.
#[test]
fn runtime_hooks_match_python_argv() {
    let stale = [
        "--executable-path",
        "old",
        "--executable-path=older",
        "--keep",
    ];
    let chrome_hook = Some("chrome_executable_path");

    // No hook, or an unknown one, leaves the args alone.
    let tree = new_tree();
    let bare = host(&tree, &[]);
    assert_eq!(
        runtime_args(None, &strings(&stale), &bare).expect("args"),
        strings(&stale)
    );
    assert_eq!(
        runtime_args(Some("other"), &strings(&stale), &bare).expect("args"),
        strings(&stale)
    );

    // Nothing found: the stale flag is stripped and none is added.
    assert_eq!(
        runtime_args(chrome_hook, &strings(&stale), &bare).expect("args"),
        strings(&["--keep"])
    );

    // The first existing environment candidate wins, `~` expanding to the home.
    let tree = new_tree();
    let chosen = executable(&tree.home.join("chrome-env"));
    let env_host = host(
        &tree,
        &[
            ("GOBBY_CHROME_EXECUTABLE_PATH", "/missing/chrome"),
            ("CHROME_EXECUTABLE_PATH", "~/chrome-env"),
            ("PUPPETEER_EXECUTABLE_PATH", "/missing/puppeteer"),
        ],
    );
    assert_eq!(
        runtime_args(chrome_hook, &strings(&stale), &env_host).expect("args"),
        vec!["--keep".to_owned(), format!("--executable-path={chosen}")]
    );

    // Then the first PATH command, in Python's order.
    let tree = new_tree();
    let bin = tree.root.join("bin");
    let chromium = executable(&bin.join("chromium"));
    let msedge = executable(&bin.join("msedge"));
    let path_host = host(&tree, &[("PATH", &bin.display().to_string())]);
    assert_eq!(
        runtime_args(chrome_hook, &[], &path_host).expect("args"),
        vec![format!("--executable-path={chromium}")]
    );
    fs::remove_file(&chromium).expect("chromium removed");
    assert_eq!(
        runtime_args(chrome_hook, &[], &path_host).expect("args"),
        vec![format!("--executable-path={msedge}")]
    );

    // Then the platform's fixed paths, under the root and the home.
    let tree = new_tree();
    let fixed = if cfg!(target_os = "macos") {
        executable(
            &tree
                .home
                .join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        )
    } else {
        executable(&tree.root.join("usr/bin/chromium"))
    };
    assert_eq!(
        runtime_args(chrome_hook, &[], &host(&tree, &[])).expect("args"),
        vec![format!("--executable-path={fixed}")]
    );

    // Then the cache globs under the home, newest name first.
    let tree = new_tree();
    let (older, newer) = if cfg!(target_os = "macos") {
        let app = "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing";
        (
            format!("Library/Caches/ms-playwright/chromium-1100/{app}"),
            format!("Library/Caches/ms-playwright/chromium-1200/{app}"),
        )
    } else {
        (
            ".cache/ms-playwright/chromium-1100/chrome-linux/chrome".to_owned(),
            ".cache/ms-playwright/chromium-1200/chrome-linux/chrome".to_owned(),
        )
    };
    executable(&tree.home.join(older));
    let newest = executable(&tree.home.join(newer));
    assert_eq!(
        runtime_args(chrome_hook, &[], &host(&tree, &[])).expect("args"),
        vec![format!("--executable-path={newest}")]
    );

    // loopback_browser is refused, even with a browser found, until its config is declared data.
    let tree = new_tree();
    let chrome = executable(&tree.home.join("chrome"));
    let loopback = host(&tree, &[("GOBBY_CHROME_EXECUTABLE_PATH", &chrome)]);
    let refused = runtime_args(
        Some("loopback_browser"),
        &strings(&["synthetic-server"]),
        &loopback,
    );
    assert!(
        refused.is_err_and(|error| error.kind() == std::io::ErrorKind::Unsupported),
        "the loopback hook is refused"
    );

    // Hooks run before expansion, on the literal args: a placeholder that expands to the flag
    // is not stripped, and with no Chrome found none is added.
    let tree = new_tree();
    let prepared = prepare(
        &ServerSpec {
            runtime_hook: Some("chrome_executable_path".to_owned()),
            ..launch("npx", &["--executable-path=old", "${FLAG}"], &[])
        },
        &host(&tree, &[("FLAG", "--executable-path=/x")]),
    )
    .expect("a prepared launch");
    assert_eq!(prepared.args, strings(&["--executable-path=/x"]));
}

// Plan 1.2.3-1.2.5: supervision and the server log. The pool runs in an owner harness process
// (the fixture's `--own-pool`), so a test can kill the owner and give it an isolated
// `GOBBY_HOME`. Asserts carry no pid and no log text.

/// How long the owner harness gets to connect and start the grandchild; a loaded shared host
/// needs more than the plan's reap budget.
#[cfg(unix)]
const READY_BUDGET: Duration = Duration::from_secs(60);
/// The plan's budget for the whole server group to be gone.
#[cfg(unix)]
const REAP_BUDGET: Duration = Duration::from_secs(10);

/// An owner harness and its record directory and Gobby home. Dropping it SIGKILLs the harness
/// through its own handle and removes the record directory. That stops the rest: a server exits
/// when its stdin closes, and the grandchild exits once the directory is gone. The test signals
/// no recorded pid.
#[cfg(unix)]
struct Owner {
    harness: Option<Child>,
    dir: TempDir,
    home: TempDir,
}

#[cfg(unix)]
impl Owner {
    fn start(mode: &str, text: &str) -> Self {
        let dir = fixture_dir();
        let home = fixture_dir();
        let harness = Command::new(FIXTURE)
            .arg("--own-pool")
            .arg(dir.path())
            .arg(mode)
            .arg(text)
            .env("GOBBY_HOME", home.path())
            .env_remove("GDAEMON_MCP_FIXTURE_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the owner harness starts");
        Self {
            harness: Some(harness),
            dir,
            home,
        }
    }

    /// Whether the harness reported its mode done within [`READY_BUDGET`].
    fn ready(&self) -> bool {
        within(READY_BUDGET, || self.dir.path().join("ready").exists())
    }

    /// The server's pid and its grandchild's, as the server recorded them. Only positive pids
    /// are kept, so a probe never addresses a process group.
    fn pids(&self) -> Vec<i32> {
        fs::read_to_string(self.dir.path().join("pids"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .filter(|&pid: &i32| pid > 0)
            .collect()
    }

    /// SIGKILLs the harness and reaps it.
    fn kill(&mut self) {
        if let Some(mut harness) = self.harness.take() {
            let _ = harness.kill();
            let _ = harness.wait();
        }
    }

    /// Whether the harness exited successfully within [`READY_BUDGET`].
    fn exited_cleanly(&mut self) -> bool {
        let Some(harness) = self.harness.as_mut() else {
            return false;
        };
        let mut status = None;
        within(READY_BUDGET, || {
            status = harness.try_wait().ok().flatten();
            status.is_some()
        });
        if status.is_some() {
            self.harness = None;
        }
        status.is_some_and(|status| status.success())
    }
}

#[cfg(unix)]
impl Drop for Owner {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Polls `done` every 50 ms until it holds or `budget` passes.
#[cfg(unix)]
fn within(budget: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // SAFETY: signal zero only probes whether the pid exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Whether every pid is gone within [`REAP_BUDGET`].
#[cfg(unix)]
fn all_gone(pids: &[i32]) -> bool {
    within(REAP_BUDGET, || !pids.iter().any(|&pid| alive(pid)))
}

/// Plan 1.2.3: SIGKILL of the process that owns the pool leaves no server or grandchild alive
/// within 10 seconds.
#[cfg(unix)]
#[test]
fn owner_death_reaps_server_group() {
    let mut owner = Owner::start("hold", "");
    assert!(
        owner.ready(),
        "the owner connected and the server spawned a grandchild"
    );
    let pids = owner.pids();
    assert!(
        pids.len() == 2,
        "the server recorded itself and its grandchild"
    );
    assert!(
        pids.iter().all(|&pid| alive(pid)),
        "the server and grandchild run"
    );

    owner.kill();

    assert!(
        all_gone(&pids),
        "the server and its grandchild are gone within 10 seconds of the owner's death"
    );
}

/// Plan 1.2.4: disconnect and idle close terminate the whole group, grandchild included.
#[cfg(unix)]
#[test]
fn disconnect_reaps_grandchildren() {
    for mode in ["disconnect", "idle"] {
        let owner = Owner::start(mode, "");
        assert!(
            owner.ready(),
            "the {mode} owner connected and the server spawned a grandchild"
        );
        let pids = owner.pids();
        assert!(
            pids.len() == 2,
            "the {mode} server recorded itself and its grandchild"
        );
        assert!(
            all_gone(&pids),
            "{mode} leaves no server or grandchild alive while the owner lives"
        );
    }
}

/// Plan 1.2.5: server stderr is appended to `<gobby_home>/logs/mcp-servers.log`, which only its
/// owner can read.
#[cfg(unix)]
#[test]
fn stderr_reaches_server_log() {
    use std::os::unix::fs::PermissionsExt as _;

    const MARKER: &str = "gdaemon-mcp-stdio-stderr-marker";
    let mut owner = Owner::start("stderr", MARKER);
    assert!(
        owner.exited_cleanly(),
        "the owner called the stderr tool and shut its pool down"
    );

    let log = owner.home.path().join("logs").join("mcp-servers.log");
    let metadata = fs::metadata(&log);
    assert!(metadata.is_ok(), "the server log exists under GOBBY_HOME");
    let mode = metadata.map(|metadata| metadata.permissions().mode() & 0o777);
    assert!(
        mode.is_ok_and(|mode| mode == 0o600),
        "the server log is mode 0600"
    );
    let text = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        text.contains(MARKER),
        "the server's stderr line is in the log"
    );
}

/// Requests one call with the server log at `log`. Answers whether the call succeeded and
/// whether a server process started.
#[cfg(unix)]
async fn call_with_log(log: &Path) -> (bool, bool) {
    let dir = fixture_dir();
    let record = dir.path().display().to_string();
    let server = spec(
        "log-target",
        FIXTURE,
        &[("GDAEMON_MCP_FIXTURE_DIR", &record)],
    );
    let pool = Pool::new(PoolConfig {
        server_log: log.to_owned(),
        ..one_shot_config(dir.path())
    });
    let reply = pool
        .request(McpRequest {
            call_id: "stdio-start-admission".to_owned(),
            op: McpOp::CallTool,
            server,
            tool: Some("stderr".to_owned()),
            arguments: json!({"text": LOG_MARKER}).as_object().cloned(),
            uri: None,
            timeout_ms: 60_000,
        })
        .await;
    pool.shutdown().await;
    (
        matches!(reply, McpReply::Ok { .. }),
        dir.path().join("launches").exists(),
    )
}

#[cfg(unix)]
const LOG_MARKER: &str = "stdio-start-admission-marker";

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("a mode change");
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path)
        .expect("the file exists")
        .permissions()
        .mode()
        & 0o777
}

/// A private log keeps its content, and a readable directory is made private.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_existing_private_server_log_is_kept() {
    let dir = fixture_dir();
    let log = dir.path().join("mcp-servers.log");
    fs::write(&log, "earlier\n").expect("an existing log");
    set_mode(&log, 0o600);
    set_mode(dir.path(), 0o755);

    let (answered, _) = call_with_log(&log).await;
    assert!(answered, "the server launches with a private log");
    assert!(mode_of(dir.path()) == 0o700, "the directory is now private");
    assert!(
        fs::read_to_string(&log).is_ok_and(|text| text.starts_with("earlier\n")),
        "the existing log contents are retained"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_formerly_readable_server_log_gets_a_private_inode() {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    for mode in [0o640, 0o604] {
        let dir = fixture_dir();
        let log = dir.path().join("mcp-servers.log");
        fs::write(&log, "earlier\n").expect("an existing log");
        set_mode(&log, mode);
        let mut old = fs::File::open(&log).expect("an existing read handle");
        let old_inode = old.metadata().expect("old inode metadata").ino();

        assert_eq!(call_with_log(&log).await, (true, true));

        assert_ne!(
            fs::metadata(&log).expect("new inode metadata").ino(),
            old_inode
        );
        assert_eq!(mode_of(&log), 0o600);
        let mut old_contents = String::new();
        old.read_to_string(&mut old_contents)
            .expect("read old inode");
        assert_eq!(old_contents, "earlier\n");
        assert!(fs::read_to_string(&log).is_ok_and(|text| text.contains(LOG_MARKER)));
    }
}

/// A log name that leads to another private file is refused before any server starts.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_linked_server_log_starts_no_process() {
    for kind in ["symlink", "hard link"] {
        let dir = fixture_dir();
        let other = dir.path().join("other");
        let log = dir.path().join("mcp-servers.log");
        fs::write(&other, "").expect("another file");
        set_mode(&other, 0o600);
        if kind == "symlink" {
            std::os::unix::fs::symlink(&other, &log).expect("a symlink");
        } else {
            fs::hard_link(&other, &log).expect("a hard link");
        }

        let (answered, started) = call_with_log(&log).await;

        assert!(!answered && !started, "a {kind} log starts no server");
    }
}

/// A FIFO at the log path is refused at once, with or without a reader, so no open outlives its
/// connect.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fifo_server_log_is_refused_without_blocking() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let dir = fixture_dir();
    let log = dir.path().join("mcp-servers.log");
    let name = std::ffi::CString::new(log.as_os_str().as_bytes()).expect("a path with no NUL");
    // SAFETY: `name` is a valid NUL-terminated string that outlives the call.
    let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(made, 0, "mkfifo");

    let before = Instant::now();
    let unread = call_with_log(&log).await;
    let waited = before.elapsed();
    // The reader also frees an open that did block, so a failure ends instead of hanging.
    let _reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&log)
        .expect("a reader");
    let read = call_with_log(&log).await;

    // The spec's connect timeout is 30 seconds.
    assert!(
        waited < Duration::from_secs(30),
        "the open does not wait for a reader"
    );
    assert!(
        unread == (false, false) && read == (false, false),
        "a FIFO log starts no server"
    );
}

/// A log directory that is a symlink, or that group or others can write, is refused: its entries
/// are not the owner's to trust.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untrusted_log_directory_starts_no_process() {
    let dir = fixture_dir();
    let group = dir.path().join("group");
    fs::create_dir(&group).expect("a directory");
    set_mode(&group, 0o770);
    let world = dir.path().join("world");
    fs::create_dir(&world).expect("a directory");
    set_mode(&world, 0o707);
    let private = dir.path().join("private");
    fs::create_dir(&private).expect("a directory");
    let linked = dir.path().join("linked");
    std::os::unix::fs::symlink(&private, &linked).expect("a symlink");

    for (kind, directory) in [
        ("group-writable", &group),
        ("world-writable", &world),
        ("symlinked", &linked),
    ] {
        let log = directory.join("mcp-servers.log");
        let outcome = call_with_log(&log).await;
        assert!(
            outcome == (false, false),
            "a {kind} log directory starts no server"
        );
        assert!(!log.exists(), "no log is created in a {kind} directory");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untrusted_log_ancestor_is_refused_before_creation() {
    let dir = fixture_dir();
    let ancestor = dir.path().join("ancestor");
    fs::create_dir(&ancestor).expect("an ancestor of the log directory");
    set_mode(&ancestor, 0o770);
    let logs = ancestor.join("logs");

    assert_eq!(
        call_with_log(&logs.join("mcp-servers.log")).await,
        (false, false)
    );
    assert!(
        !logs.exists(),
        "the unsafe ancestor was rejected before creation"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_symlink_above_the_log_directory_starts_no_process() {
    let dir = fixture_dir();
    let actual = dir.path().join("actual");
    fs::create_dir(&actual).expect("the real ancestor");
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&actual, &alias).expect("a symlink ancestor");

    assert_eq!(
        call_with_log(&alias.join("logs/mcp-servers.log")).await,
        (false, false)
    );
    assert!(
        !actual.join("logs").exists(),
        "the target directory was untouched"
    );
}

#[cfg(target_os = "macos")]
fn add_launch_fixture_acl(path: &Path, entry: &str) {
    let status = Command::new("/bin/chmod")
        .args(["+a", entry])
        .arg(path)
        .status()
        .expect("install a macOS ACL on the temporary fixture");
    assert!(status.success(), "the ACL fixture was installed");
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ancestor_deny_delete_acl_allows_a_private_stdio_launch() {
    let dir = fixture_dir();
    add_launch_fixture_acl(dir.path(), "group:everyone deny delete");
    let log = dir.path().join("logs/mcp-servers.log");

    assert_eq!(call_with_log(&log).await, (true, true));
    assert_eq!(mode_of(&log), 0o600);
    assert!(fs::read_to_string(&log).is_ok_and(|text| text.contains(LOG_MARKER)));
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acl_exposed_log_directory_is_refused_before_creation() {
    let dir = fixture_dir();
    add_launch_fixture_acl(dir.path(), "group:everyone allow list,search");
    let log = dir.path().join("mcp-servers.log");

    assert_eq!(call_with_log(&log).await, (false, false));
    assert!(!log.exists(), "the exposed directory gains no log");
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acl_exposed_server_log_starts_no_process() {
    let dir = fixture_dir();
    let log = dir.path().join("mcp-servers.log");
    fs::write(&log, "earlier\n").expect("an existing log");
    set_mode(&log, 0o600);
    add_launch_fixture_acl(&log, "group:everyone allow read");

    assert_eq!(call_with_log(&log).await, (false, false));
    assert!(fs::read_to_string(&log).is_ok_and(|text| text == "earlier\n"));
}

// MUX-2: a stored `runtime_launch` declaration at launch. It is checked before any process
// starts, its file lives in the trusted root `<gobby_home>/mcp`, and it reaches the child once,
// through argv only. The flag and content are synthetic.

const CONFIG_FLAG: &str = "--fixture-config";

fn content_declaration() -> Value {
    json!({"config_file": {"argument": CONFIG_FLAG, "content": {"label": "inert"}}})
}

fn path_declaration(path: &str) -> Value {
    json!({"config_file": {"argument": CONFIG_FLAG, "path": path}})
}

fn declared(runtime_launch: Value, args: &[&str]) -> ServerSpec {
    ServerSpec {
        runtime_launch: Some(runtime_launch),
        ..launch("fixture-server", args, &[])
    }
}

/// The one file the config flag passes, after asserting the flag appears exactly once, joined.
fn passed_file(args: &[String]) -> PathBuf {
    let joined = format!("{CONFIG_FLAG}=");
    let flags: Vec<&String> = args
        .iter()
        .filter(|arg| *arg == CONFIG_FLAG || arg.starts_with(&joined))
        .collect();
    assert_eq!(flags.len(), 1, "the config flag appears exactly once");
    PathBuf::from(
        flags[0]
            .strip_prefix(&joined)
            .expect("the flag carries its file joined"),
    )
}

/// The trusted root made by hand, as a launch would leave it.
#[cfg(unix)]
fn private_root(tree: &Tree) {
    fs::create_dir(&tree.launch_root).expect("the trusted root");
    set_mode(&tree.launch_root, 0o700);
}

/// A content declaration becomes one owner-only file in the trusted root, passed once through
/// argv: older split and joined copies of the flag are dropped, and the environment is unchanged.
#[cfg(unix)]
#[test]
fn a_content_declaration_becomes_one_private_config_file() {
    let tree = new_tree();
    let env = host(&tree, &[("PATH", "/host/bin")]);
    let args = [
        "keep",
        CONFIG_FLAG,
        "old.json",
        "--fixture-config=older.json",
        "last",
    ];
    let plain = prepare(&launch("fixture-server", &args, &[]), &env).expect("an undeclared launch");
    let prepared =
        prepare(&declared(content_declaration(), &args), &env).expect("a declared launch");

    let file = passed_file(&prepared.args);
    let kept: Vec<String> = prepared
        .args
        .iter()
        .filter(|arg| !arg.starts_with(CONFIG_FLAG))
        .cloned()
        .collect();
    assert_eq!(
        kept,
        strings(&["keep", "last"]),
        "the other arguments keep their order"
    );
    assert_eq!(
        prepared.env, plain.env,
        "the config never reaches the environment"
    );
    assert_eq!(
        fs::canonicalize(file.parent().expect("a parent")).expect("the file's directory"),
        fs::canonicalize(&tree.launch_root).expect("the trusted root"),
        "the file sits in the trusted root"
    );
    let written: Value =
        serde_json::from_slice(&fs::read(&file).expect("the config file")).expect("JSON");
    assert_eq!(
        written,
        json!({"label": "inert"}),
        "the file holds the declared content"
    );
    assert_eq!(mode_of(&file), 0o600, "the file is owner-only");
    assert_eq!(
        mode_of(&tree.launch_root),
        0o700,
        "the trusted root is private"
    );
}

/// The flag is placed after `${VAR}` expansion, so an expanded argument cannot add a second
/// copy, split or joined, and the declared file is not itself expanded.
#[cfg(unix)]
#[test]
fn an_expanded_argument_cannot_add_a_second_config_flag() {
    let tree = new_tree();
    let env = host(
        &tree,
        &[
            ("SPLIT", CONFIG_FLAG),
            ("JOINED", "--fixture-config=/outside.json"),
        ],
    );
    let prepared = prepare(
        &declared(
            content_declaration(),
            &[
                "${SPLIT}",
                "smuggled.json",
                "${JOINED}",
                "${UNSET:---fixture-config=/default.json}",
            ],
        ),
        &env,
    )
    .expect("a declared launch");
    let file = passed_file(&prepared.args);
    assert_eq!(
        fs::canonicalize(file.parent().expect("a parent")).expect("the file's directory"),
        fs::canonicalize(&tree.launch_root).expect("the trusted root"),
        "the one flag passes the declared file"
    );
    assert!(
        !prepared.args.iter().any(|arg| arg == "smuggled.json"),
        "the value of an expanded split flag is dropped with it"
    );
}

/// A path declaration inside the trusted root, relative to it or absolute, is passed as its
/// resolved file.
#[cfg(unix)]
#[test]
fn a_path_declaration_inside_the_root_is_passed_resolved() {
    let tree = new_tree();
    private_root(&tree);
    let inside = tree.launch_root.join("inside.json");
    fs::write(&inside, "{}").expect("a config file");
    set_mode(&inside, 0o600);
    let resolved = fs::canonicalize(&inside).expect("the config file");
    let env = host(&tree, &[]);
    for path in ["inside.json".to_owned(), inside.display().to_string()] {
        let prepared =
            prepare(&declared(path_declaration(&path), &["keep"]), &env).expect("a declared path");
        assert_eq!(
            passed_file(&prepared.args),
            resolved,
            "{path} is passed resolved"
        );
        assert!(
            prepared.args.contains(&"keep".to_owned()),
            "other arguments stay"
        );
    }
}

/// A path that resolves outside the trusted root, through `..`, an absolute path or a symlink,
/// or that does not exist, refuses the launch.
#[cfg(unix)]
#[test]
fn a_path_declaration_outside_the_root_is_refused() {
    let tree = new_tree();
    private_root(&tree);
    let outside = tree
        .launch_root
        .parent()
        .expect("the Gobby home")
        .join("outside.json");
    fs::write(&outside, "{}").expect("a file outside the root");
    std::os::unix::fs::symlink(&outside, tree.launch_root.join("linked.json")).expect("a symlink");
    let env = host(&tree, &[]);
    for path in [
        "../outside.json".to_owned(),
        outside.display().to_string(),
        "linked.json".to_owned(),
        "missing.json".to_owned(),
    ] {
        assert!(
            prepare(&declared(path_declaration(&path), &[]), &env).is_err(),
            "{path} is refused"
        );
    }
}

/// A malformed declaration refuses the launch with an error that never repeats it, writes
/// nothing, and the spec's `Debug` shows only that one is present.
#[test]
fn a_malformed_declaration_is_refused_without_echoing_it() {
    let tree = new_tree();
    let env = host(&tree, &[]);
    let marker = "MARKER-value";
    for declaration in [
        json!(marker),
        json!({"other": marker}),
        json!({"config_file": {"argument": marker, "content": {}}}),
        json!({"config_file": {"argument": CONFIG_FLAG, "content": {"k": marker}, "path": marker}}),
        json!({"config_file": {"argument": CONFIG_FLAG, "path": format!("{marker}\n")}}),
    ] {
        let spec = declared(declaration, &[]);
        let error = prepare(&spec, &env).expect_err("a malformed declaration is refused");
        assert!(
            !error.to_string().contains(marker) && !format!("{error:?}").contains(marker),
            "the error does not repeat the declaration"
        );
        assert!(
            !format!("{spec:?}").contains(marker),
            "Debug shows only that a declaration is present"
        );
    }
    assert!(
        !tree.launch_root.exists(),
        "a refused declaration writes nothing"
    );
}

/// With no trusted root, a declared config refuses the launch.
#[test]
fn a_declaration_without_a_trusted_root_is_refused() {
    let tree = new_tree();
    let env = Host {
        launch_root: None,
        ..host(&tree, &[])
    };
    assert!(
        prepare(&declared(content_declaration(), &[]), &env).is_err(),
        "a declaration needs a trusted root"
    );
}

/// The loopback hook still refuses without a declared config. With one it prepares, adding the
/// Chrome path as Python's hook does, and the declared config flag.
#[cfg(unix)]
#[test]
fn the_loopback_hook_prepares_only_with_a_declared_config() {
    let tree = new_tree();
    let chrome = executable(&tree.home.join("chrome"));
    let env = host(&tree, &[("GOBBY_CHROME_EXECUTABLE_PATH", &chrome)]);
    let loopback = |runtime_launch: Option<Value>| ServerSpec {
        runtime_hook: Some("loopback_browser".to_owned()),
        runtime_launch,
        ..launch("fixture-server", &["keep"], &[])
    };
    assert!(
        prepare(&loopback(None), &env).is_err(),
        "the loopback hook without a declaration is refused"
    );
    let prepared =
        prepare(&loopback(Some(content_declaration())), &env).expect("a declared loopback launch");
    passed_file(&prepared.args);
    assert!(
        prepared
            .args
            .contains(&format!("--executable-path={chrome}")),
        "the Chrome path is added"
    );
    assert!(
        prepared.args.contains(&"keep".to_owned()),
        "other arguments stay"
    );
}

/// A trusted root that others can write, or that is a symlink, refuses both sources before any
/// file is written or its mode changed. The stdio launch spawns only after `prepare` succeeds, so
/// a refusal here starts no child.
#[cfg(unix)]
#[test]
fn an_untrusted_config_root_is_refused() {
    let tree = new_tree();
    let parent = tree.launch_root.parent().expect("the Gobby home");
    let group = parent.join("group");
    let world = parent.join("world");
    let private = parent.join("private");
    for (directory, mode) in [(&group, 0o770), (&world, 0o707), (&private, 0o700)] {
        fs::create_dir(directory).expect("a directory");
        set_mode(directory, mode);
        fs::write(directory.join("inside.json"), "{}").expect("a config file");
        set_mode(&directory.join("inside.json"), 0o600);
    }
    let linked = parent.join("linked");
    std::os::unix::fs::symlink(&private, &linked).expect("a symlink");

    for (kind, root, mode) in [
        ("group-writable", &group, 0o770),
        ("world-writable", &world, 0o707),
        ("symlinked", &linked, 0o700),
    ] {
        let env = Host {
            launch_root: Some(root.clone()),
            ..host(&tree, &[])
        };
        for declaration in [content_declaration(), path_declaration("inside.json")] {
            assert!(
                prepare(&declared(declaration, &[]), &env).is_err(),
                "a {kind} root is refused"
            );
        }
        let real = fs::canonicalize(root).expect("the root's directory");
        let written: Vec<_> = fs::read_dir(&real)
            .expect("the root's entries")
            .map(|entry| entry.expect("an entry").file_name())
            .filter(|name| name != "inside.json")
            .collect();
        assert!(written.is_empty(), "nothing is written in a {kind} root");
        assert_eq!(mode_of(&real), mode, "a {kind} root keeps its mode");
    }
}

/// A path declaration inside the trusted root is refused when its file grants any group or other
/// access.
#[cfg(unix)]
#[test]
fn an_in_root_path_others_can_access_is_refused() {
    let tree = new_tree();
    private_root(&tree);
    let env = host(&tree, &[]);
    for mode in [0o640, 0o604, 0o620, 0o602] {
        let file = tree.launch_root.join(format!("open-{mode:o}.json"));
        fs::write(&file, "{}").expect("a config file");
        set_mode(&file, mode);
        let path = file.display().to_string();
        assert!(
            prepare(&declared(path_declaration(&path), &[]), &env).is_err(),
            "a {mode:o} config file is refused"
        );
    }
}

/// A path declaration in a folder below the trusted root is refused, even a private one, so no
/// unchecked component sits between the root and the file.
#[cfg(unix)]
#[test]
fn a_nested_path_declaration_is_refused() {
    let tree = new_tree();
    private_root(&tree);
    let nested = tree.launch_root.join("nested");
    fs::create_dir(&nested).expect("a nested folder");
    set_mode(&nested, 0o700);
    fs::write(nested.join("inside.json"), "{}").expect("a config file");
    set_mode(&nested.join("inside.json"), 0o600);
    let env = host(&tree, &[]);
    assert!(
        prepare(&declared(path_declaration("nested/inside.json"), &[]), &env).is_err(),
        "a nested config file is refused"
    );
}

/// The declared flag stays in the option region: it goes before the first `--`, which is kept
/// and never taken as a flag's value, and copies after the boundary stay positional.
#[cfg(unix)]
#[test]
fn the_config_flag_stays_before_an_end_of_options_boundary() {
    let tree = new_tree();
    let env = host(&tree, &[]);
    let prepared = prepare(
        &declared(
            content_declaration(),
            &["keep", CONFIG_FLAG, "--", "positional", CONFIG_FLAG],
        ),
        &env,
    )
    .expect("a declared launch");
    let boundary = prepared
        .args
        .iter()
        .position(|arg| arg == "--")
        .expect("the boundary is kept");
    let file = passed_file(&prepared.args[..boundary]);
    assert_eq!(
        prepared.args,
        vec![
            "keep".to_owned(),
            format!("{CONFIG_FLAG}={}", file.display()),
            "--".to_owned(),
            "positional".to_owned(),
            CONFIG_FLAG.to_owned(),
        ],
        "the flag ends the option region and the positional args are unchanged"
    );
}

/// A trusted root below an ancestor that others can write is refused, unless that ancestor is
/// sticky, as a shared temporary directory is.
#[cfg(unix)]
#[test]
fn a_config_root_below_a_writable_ancestor_is_refused() {
    let tree = new_tree();
    let gobby_home = tree
        .launch_root
        .parent()
        .expect("the Gobby home")
        .to_owned();
    let env = host(&tree, &[]);
    for mode in [0o770, 0o707] {
        set_mode(&gobby_home, mode);
        assert!(
            prepare(&declared(content_declaration(), &[]), &env).is_err(),
            "a root below a {mode:o} ancestor is refused"
        );
        assert!(
            !tree.launch_root.exists(),
            "the unsafe root was never created"
        );
    }
    set_mode(&gobby_home, 0o1777);
    let prepared =
        prepare(&declared(content_declaration(), &[]), &env).expect("a sticky ancestor is trusted");
    passed_file(&prepared.args);
    set_mode(&gobby_home, 0o755);
}

#[cfg(unix)]
#[test]
fn a_symlink_above_the_config_root_is_refused_before_creation() {
    let tree = new_tree();
    let actual = tree.launch_root.parent().expect("the real home");
    let alias = actual.with_file_name("alias");
    std::os::unix::fs::symlink(actual, &alias).expect("a symlink ancestor");
    let env = Host {
        launch_root: Some(alias.join("mcp")),
        ..host(&tree, &[])
    };

    assert!(prepare(&declared(content_declaration(), &[]), &env).is_err());
    assert!(
        !tree.launch_root.exists(),
        "the target directory was untouched"
    );
}

#[cfg(unix)]
#[test]
fn a_config_symlink_to_a_file_in_the_same_root_is_refused() {
    let tree = new_tree();
    private_root(&tree);
    let actual = tree.launch_root.join("actual.json");
    fs::write(&actual, "{}").expect("a private config");
    set_mode(&actual, 0o600);
    let alias = tree.launch_root.join("alias.json");
    std::os::unix::fs::symlink(&actual, &alias).expect("a symlink to the config");

    let declaration = declared(path_declaration("alias.json"), &[]);
    assert!(prepare(&declaration, &host(&tree, &[])).is_err());
    assert!(fs::read_to_string(&actual).is_ok_and(|text| text == "{}"));
}

#[cfg(target_os = "macos")]
#[test]
fn an_acl_exposed_config_root_is_refused_before_writing() {
    let tree = new_tree();
    private_root(&tree);
    add_launch_fixture_acl(&tree.launch_root, "group:everyone allow list,search");

    let declaration = declared(content_declaration(), &[]);
    assert!(prepare(&declaration, &host(&tree, &[])).is_err());
    let entries = fs::read_dir(&tree.launch_root).expect("read the fixture directory");
    assert_eq!(entries.count(), 0);
}

#[cfg(target_os = "macos")]
#[test]
fn an_acl_exposed_config_file_is_refused() {
    let tree = new_tree();
    private_root(&tree);
    let path = tree.launch_root.join("config.json");
    fs::write(&path, "{}").expect("a private config");
    set_mode(&path, 0o600);
    add_launch_fixture_acl(&path, "group:everyone allow read");

    let declaration = declared(path_declaration("config.json"), &[]);
    assert!(prepare(&declaration, &host(&tree, &[])).is_err());
    assert!(fs::read_to_string(&path).is_ok_and(|text| text == "{}"));
}

/// A spec without a declaration keeps its wire form, so its pool fingerprint is unchanged, and a
/// declared one round-trips.
#[test]
fn the_declaration_is_optional_on_the_wire() {
    let plain = serde_json::to_value(spec("wire", "fixture-server", &[])).expect("JSON");
    assert!(
        plain.get("runtime_launch").is_none(),
        "an undeclared spec serializes without the field"
    );
    let declared = declared(content_declaration(), &[]);
    let round: ServerSpec =
        serde_json::from_value(serde_json::to_value(&declared).expect("JSON")).expect("a spec");
    assert_eq!(round, declared, "a declared spec round-trips");
}
