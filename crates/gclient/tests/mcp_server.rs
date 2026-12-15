use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout};

// The gmcp wire suite already records both unauthenticated probes and authenticated
// calls. The gclient mock records only requests that passed its bearer check.
mod stub_daemon {
    include!("../../gmcp/tests/stub_daemon/mod.rs");
}
use stub_daemon::{Response, StubDaemon};

const CLI: &str = env!("CARGO_BIN_EXE_gclient");
const FIXTURE_TOKEN: &str = "mcp-launch-fixture";

fn gmcp_name() -> String {
    format!("gmcp{}", env::consts::EXE_SUFFIX)
}

fn gmcp_path(home: &Path) -> PathBuf {
    home.join("bin").join(gmcp_name())
}

fn install_candidate(home: &Path) -> Result<()> {
    let candidate = env::var_os("GOBBY_TEST_GMCP_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(CLI).with_file_name(gmcp_name()));
    let installed_bin = gobby_core::gobby_home()?.join("bin");
    copy_candidate(home, &candidate, Some(&installed_bin))
}

/// Copies a built gmcp into the fixture home. The candidate must be an absolute regular
/// file that resolves outside `installed_bin`, so no test can exercise the managed install.
fn copy_candidate(home: &Path, candidate: &Path, installed_bin: Option<&Path>) -> Result<()> {
    ensure!(
        candidate.is_absolute() && candidate.is_file(),
        "gmcp candidate must be an absolute existing file: {}; build the checkout's gobby-mcp binary or set GOBBY_TEST_GMCP_BIN",
        candidate.display()
    );
    let source = candidate.canonicalize()?;
    if let Some(dir) = installed_bin {
        // A machine without a managed install has nothing to exclude.
        if dir.try_exists()? {
            ensure!(
                !source.starts_with(dir.canonicalize()?),
                "use a built gmcp candidate outside the installed bin directory: {}",
                candidate.display()
            );
        }
    }
    fs::create_dir_all(home.join("bin"))?;
    fs::copy(&source, gmcp_path(home))
        .with_context(|| format!("copy built gmcp candidate {}", source.display()))?;
    Ok(())
}

#[test]
fn candidate_override_rejects_relative_file() -> Result<()> {
    let fixture_home = tempfile::tempdir()?;
    let relative = Path::new("Cargo.toml");
    assert!(relative.is_file(), "the test runs from its Cargo package");

    assert!(copy_candidate(fixture_home.path(), relative, None).is_err());
    assert!(!gmcp_path(fixture_home.path()).exists());
    Ok(())
}

#[test]
fn candidate_override_rejects_installed_binary() -> Result<()> {
    let fixture_home = tempfile::tempdir()?;
    let installed_home = tempfile::tempdir()?;
    let installed_bin = installed_home.path().join("bin");
    fs::create_dir(&installed_bin)?;
    let installed = gmcp_path(installed_home.path());
    fs::write(&installed, b"synthetic installed helper")?;

    assert!(copy_candidate(fixture_home.path(), &installed, Some(&installed_bin)).is_err());
    assert!(!gmcp_path(fixture_home.path()).exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn candidate_override_rejects_alias_of_installed_binary() -> Result<()> {
    let fixture_home = tempfile::tempdir()?;
    let installed_home = tempfile::tempdir()?;
    let installed_bin = installed_home.path().join("bin");
    fs::create_dir(&installed_bin)?;
    let installed = gmcp_path(installed_home.path());
    fs::write(&installed, b"synthetic installed helper")?;
    let alias = installed_home.path().join(gmcp_name());
    std::os::unix::fs::symlink(&installed, &alias)?;

    assert!(copy_candidate(fixture_home.path(), &alias, Some(&installed_bin)).is_err());
    assert!(!gmcp_path(fixture_home.path()).exists());
    Ok(())
}

fn command(home: &Path, daemon_url: &str) -> Command {
    let mut command = Command::new(CLI);
    command
        .arg("mcp-server")
        .current_dir(home)
        .env("GOBBY_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GOBBY_DAEMON_URL", daemon_url)
        .env("GOBBY_AGENT_RUN_ID", "mcp-launch-fixture-run")
        .env_remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
        .env_remove("GOBBY_MANAGED_EXECUTION_ID")
        .env_remove("GOBBY_AGENT_API_TOKEN")
        .env_remove("GOBBY_SESSION_ID")
        .env_remove("GOBBY_PROJECT_ID")
        .env_remove("GOBBY_PANE_REF")
        .env_remove("GOBBY_WORKSPACE_ID")
        .env_remove("GOBBY_TAB_ID");
    command
}

async fn invoke(home: &Path, daemon: &StubDaemon, args: &[&str]) -> Result<Output> {
    let mut command = tokio::process::Command::from(command(home, &daemon.url()));
    Ok(command.args(args).kill_on_drop(true).output().await?)
}

fn idle_daemon() -> Result<StubDaemon> {
    StubDaemon::start(vec![Response::json(200, json!({"success": true}))])
}

async fn send(stdin: &mut ChildStdin, packet: Value) -> Result<()> {
    let mut line = serde_json::to_vec(&packet)?;
    line.push(b'\n');
    stdin.write_all(&line).await?;
    stdin.flush().await?;
    Ok(())
}

async fn response(stdout: &mut Lines<BufReader<ChildStdout>>, id: u64) -> Result<Value> {
    let line = stdout
        .next_line()
        .await?
        .with_context(|| format!("MCP response {id}: helper stdout reached EOF"))?;
    let packet: Value = serde_json::from_str(&line)?;
    assert_eq!(packet["jsonrpc"], "2.0");
    assert_eq!(packet["id"], id, "{packet}");
    packet
        .get("result")
        .cloned()
        .with_context(|| format!("MCP response {id}: {packet}"))
}

#[tokio::test]
async fn serves_initialize_list_and_call_through_real_gmcp() -> Result<()> {
    let home = tempfile::tempdir()?;
    install_candidate(home.path())?;
    fs::write(
        home.path().join("bootstrap.yaml"),
        format!("api_key: {FIXTURE_TOKEN}\n"),
    )?;
    let daemon = StubDaemon::start(vec![
        Response::json(200, json!({"success": true})),
        Response::json(200, json!({"success": true})),
        Response::json(
            200,
            json!({"success": true, "servers": [{"name": "launcher-fixture"}]}),
        ),
    ])?;
    let mut child = tokio::process::Command::from(command(home.path(), &daemon.url()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().context("helper stdin")?;
    let mut stdout = BufReader::new(child.stdout.take().context("helper stdout")?).lines();

    send(
        &mut stdin,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "launcher-fixture", "version": "0"},
            },
        }),
    )
    .await?;
    let initialized = response(&mut stdout, 1).await?;
    assert_eq!(initialized["protocolVersion"], "2025-11-25");
    assert!(
        initialized["capabilities"]["tools"].is_object(),
        "{initialized}"
    );
    daemon.wait_for_requests(1);
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await?;
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await?;
    let listed = response(&mut stdout, 2).await?;
    assert!(listed["tools"]
        .as_array()
        .context("tool list")?
        .iter()
        .any(|tool| tool["name"] == "list_mcp_servers"));
    daemon.wait_for_requests(2);
    let tool_call_started = Instant::now();
    send(
        &mut stdin,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "list_mcp_servers", "arguments": {}},
        }),
    )
    .await?;
    let called = response(&mut stdout, 3).await?;
    assert_eq!(
        called["structuredContent"]["servers"][0]["name"], "launcher-fixture",
        "{called}"
    );

    drop(stdin);
    let (extra_stdout, output) = tokio::try_join!(stdout.next_line(), child.wait_with_output())?;
    assert_eq!(extra_stdout, None);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");

    let requests = daemon.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect::<Vec<_>>(),
        [
            ("GET", "/api/health"),
            ("POST", "/api/mcp/bridge/ready"),
            ("GET", "/api/mcp/servers")
        ],
    );
    assert!(!requests[0].headers.contains_key("authorization"));
    for request in &requests[1..] {
        assert_eq!(
            request.headers["authorization"],
            format!("Bearer {FIXTURE_TOKEN}")
        );
    }
    assert_eq!(requests[1].body, json!({}));
    assert_eq!(requests[2].body, Value::Null);
    assert!(requests[1].received_at <= tool_call_started);
    assert!(requests[2].received_at >= tool_call_started);
    Ok(())
}

#[tokio::test]
async fn help_uses_gmcp_clap_on_stdout() -> Result<()> {
    let home = tempfile::tempdir()?;
    install_candidate(home.path())?;
    let daemon = idle_daemon()?;
    let output = invoke(home.path(), &daemon, &["--help"]).await?;
    let stdout = std::str::from_utf8(&output.stdout)?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stdout.contains("Usage: gmcp"), "{stdout}");
    assert!(output.stderr.is_empty(), "{output:?}");
    Ok(())
}

#[tokio::test]
async fn version_passes_through_to_gmcp() -> Result<()> {
    let home = tempfile::tempdir()?;
    install_candidate(home.path())?;
    let daemon = idle_daemon()?;
    let output = invoke(home.path(), &daemon, &["--version"]).await?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = std::str::from_utf8(&output.stdout)?;
    assert!(stdout.starts_with("gmcp "), "{stdout}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(output.stderr.is_empty(), "{output:?}");
    Ok(())
}

#[tokio::test]
async fn unexpected_argument_uses_gmcp_clap_on_stderr() -> Result<()> {
    let home = tempfile::tempdir()?;
    install_candidate(home.path())?;
    let daemon = idle_daemon()?;
    let output = invoke(home.path(), &daemon, &["extra"]).await?;
    let stderr = std::str::from_utf8(&output.stderr)?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(stderr.contains("unexpected argument 'extra'"), "{stderr}");
    assert!(stderr.contains("Usage: gmcp"), "{stderr}");
    assert!(output.stdout.is_empty(), "{output:?}");
    Ok(())
}

#[tokio::test]
async fn missing_gmcp_exits_one_with_an_explanation() -> Result<()> {
    let home = tempfile::tempdir()?;
    let daemon = idle_daemon()?;
    let output = invoke(home.path(), &daemon, &[]).await?;
    let stderr = std::str::from_utf8(&output.stderr)?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr.contains(gmcp_name().as_str()), "{stderr}");
    assert!(output.stdout.is_empty(), "{output:?}");
    Ok(())
}

#[cfg(unix)]
fn install_stub(home: &Path, script: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(home.join("bin"))?;
    let installed = gmcp_path(home);
    fs::write(&installed, script)?;
    fs::set_permissions(installed, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn launch_only_passes_arguments_without_daemon_io() -> Result<()> {
    let home = tempfile::tempdir()?;
    install_stub(home.path(), "#!/bin/sh\nprintf '%s\\n' \"$@\"\n")?;
    let daemon = idle_daemon()?;
    let output = invoke(home.path(), &daemon, &["one argument", "--sentinel"]).await?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"one argument\n--sentinel\n");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(daemon.requests().is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn helper_exit_status_and_stdio_pass_through() -> Result<()> {
    let home = tempfile::tempdir()?;
    install_stub(
        home.path(),
        "#!/bin/sh\nprintf 'fixture stdout\\n'\nprintf 'fixture stderr\\n' >&2\nexit 23\n",
    )?;
    let daemon = idle_daemon()?;
    let output = invoke(home.path(), &daemon, &[]).await?;
    assert_eq!(output.status.code(), Some(23), "{output:?}");
    assert_eq!(output.stdout, b"fixture stdout\n");
    assert_eq!(output.stderr, b"fixture stderr\n");
    Ok(())
}
