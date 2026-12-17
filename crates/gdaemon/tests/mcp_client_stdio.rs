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

use gobby_daemon::mcp_client::launch_env::{Host, expand, prepare, runtime_args};
use gobby_daemon::mcp_client::{
    McpError, McpErrorCode, McpOp, McpReply, McpRequest, Pool, PoolConfig, ServerSpec, Transport,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const FIXTURE: &str = env!("CARGO_BIN_EXE_gdaemon-mcp-fixture");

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

/// The spec env is expanded, the SDK's inherited variables come from the daemon with the spec
/// env over them, and no other daemon variable reaches the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_launches_with_the_prepared_environment() {
    let dir = tempfile::tempdir().expect("a record directory");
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

    let pool = Pool::new(PoolConfig::default());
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
    let pool = Pool::new(PoolConfig {
        connect_retry_delays: Vec::new(),
        ..PoolConfig::default()
    });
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
    let dir = tempfile::tempdir().expect("a record directory");
    let server = ServerSpec {
        runtime_hook: Some("loopback_browser".to_owned()),
        ..spec(
            "loopback",
            FIXTURE,
            &[("GDAEMON_MCP_FIXTURE_DIR", &dir.path().display().to_string())],
        )
    };
    let pool = Pool::new(PoolConfig {
        connect_retry_delays: Vec::new(),
        ..PoolConfig::default()
    });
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
}

struct Tree {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
}

fn new_tree() -> Tree {
    let dir = tempfile::tempdir().expect("a candidate tree");
    let root = dir.path().join("root");
    let home = dir.path().join("home");
    for path in [&root, &home] {
        fs::create_dir_all(path).expect("a tree directory");
    }
    Tree {
        _dir: dir,
        root,
        home,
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
