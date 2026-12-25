//! Production Windows entry contract. The Windows CI matrix compiles this test.
//! Run it against an isolated hub during the post-port Windows smoke.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use gobby_core::bootstrap::read_hub_database_bootstrap_file;
use gobby_test_support::http_sender::{agent, post_json};
use serde_json::{Value, json};
use uuid::Uuid;

use super::common::fixture_isolation::{FixtureRoot, isolated_command};
use super::common::{assert_never_dialed, recording_listener};
use super::fixture_database::ready_database;

const BOOT_WAIT: Duration = Duration::from_secs(30);
const EXIT_WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);
const SPAWN_MARKER: &str = "backend-started";
const SENTINEL_ARGS: [&str; 4] = ["/D", "/C", "echo", "started>backend-started"];

struct Daemon {
    child: Child,
    stderr: PathBuf,
}

impl Daemon {
    fn start(root: &Path, name: &str, mut command: Command) -> Result<Self> {
        let stderr = root.join(format!("{name}.log"));
        let capture = File::create(&stderr)?;
        let child = command
            .stdout(capture.try_clone()?)
            .stderr(capture)
            .spawn()
            .with_context(|| format!("spawn {name}"))?;
        Ok(Self { child, stderr })
    }

    fn diagnostics(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_else(|error| error.to_string())
    }

    fn wait_ready(&mut self, url: &str) -> Result<()> {
        let deadline = Instant::now() + BOOT_WAIT;
        let client = agent();
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!(
                    "production Windows entry exited before native readiness ({status}): {}",
                    self.diagnostics()
                );
            }
            if let Ok(response) = client.get(url).timeout(Duration::from_millis(500)).call() {
                let row: Value = serde_json::from_reader(response.into_reader())?;
                if row["done"] == true {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                bail!("native readiness did not complete: {}", self.diagnostics());
            }
            thread::sleep(POLL);
        }
    }

    fn wait_exit(&mut self, phase: &str) -> Result<ExitStatus> {
        let deadline = Instant::now() + EXIT_WAIT;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                bail!("daemon did not exit after {phase}: {}", self.diagnostics());
            }
            thread::sleep(POLL);
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn windows_command(program: &Path, root: &Path, system_root: &Path) -> Command {
    let mut command = isolated_command(program, root);
    command
        .env("SystemRoot", system_root)
        .env("USERPROFILE", root)
        .env("TEMP", root.join("tmp"))
        .env("TMP", root.join("tmp"))
        .env("PATH", root);
    command
}

#[test]
fn windows_native_entry_needs_no_worker() -> Result<()> {
    let run =
        ready_database().context("configure DATABASE_URL for the isolated Windows smoke hub")?;
    let mut db = postgres::Client::connect(run.url(), postgres::NoTls)?;
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', 'fixture')",
        &[&Uuid::new_v4(), &"windows-native-start@example.test"],
    )?;
    db.execute(
        "INSERT INTO config_store (key, value) VALUES ('test_mode', 'true') \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[],
    )?;
    let root = FixtureRoot::new(run.url());
    let system_root = PathBuf::from(std::env::var_os("SystemRoot").context("Windows SystemRoot")?);
    let cmd = system_root.join("System32").join("cmd.exe");
    ensure!(cmd.is_file(), "the backend sentinel executable is missing");
    let control = tempfile::tempdir()?;
    let mut sentinel = windows_command(&cmd, control.path(), &system_root);
    sentinel.args(SENTINEL_ARGS);
    let mut control_child = Daemon::start(control.path(), "sentinel-control", sentinel)?;
    assert!(
        control_child.wait_exit("sentinel control")?.success(),
        "{}",
        control_child.diagnostics()
    );
    assert_eq!(
        fs::read_to_string(control.path().join(SPAWN_MARKER))?.trim(),
        "started"
    );
    let backend_argv = std::iter::once(cmd.to_str().context("the sentinel path is not UTF-8")?)
        .chain(SENTINEL_ARGS)
        .collect::<Vec<_>>();
    let backend = serde_json::to_string(&backend_argv)?;
    let start = |name| {
        let mut command = windows_command(
            Path::new(env!("CARGO_BIN_EXE_gdaemon")),
            root.path(),
            &system_root,
        );
        command.arg("serve").env("GOBBY_BACKEND_COMMAND", &backend);
        Daemon::start(root.path(), name, command)
    };
    let mut bootstrap: Value = serde_json::from_reader(File::open(root.bootstrap_path())?)?;
    bootstrap["front_door"]["routes"]["tasks"] = json!("proxy");
    fs::write(root.bootstrap_path(), serde_json::to_vec(&bootstrap)?)?;

    let runtime = tokio::runtime::Runtime::new()?;
    let (_, backend_http) =
        runtime.block_on(recording_listener(loopback(root.ports.http_backend())));
    let (_, backend_ws) =
        runtime.block_on(recording_listener(loopback(root.ports.websocket_backend())));
    let http = loopback(root.ports.http);
    let ws = loopback(root.ports.websocket);
    let origin = format!("http://{http}");
    let ready = format!("{origin}/api/admin/startup-progress");
    let pid_file = root.path().join("gobby.pid");

    let mut owner = start("owner")?;
    owner.wait_ready(&ready)?;
    assert_eq!(
        fs::read_to_string(&pid_file)?.trim().parse::<u32>()?,
        owner.child.id()
    );
    let mut second = start("second")?;
    assert!(
        second.wait_exit("singleton refusal")?.success(),
        "second owner did not take the normal claim-refusal exit: {}",
        second.diagnostics()
    );
    let second_output = second.diagnostics();
    assert!(
        second_output.contains("runtime singleton claim unavailable"),
        "second gdaemon did not report a refused singleton claim: {second_output}"
    );
    assert_eq!(
        fs::read_to_string(&pid_file)?.trim().parse::<u32>()?,
        owner.child.id()
    );
    owner.wait_ready(&ready)?;

    // This key was generated in the test's temporary home by the production startup.
    let key = read_hub_database_bootstrap_file(&root.bootstrap_path())?
        .and_then(|bootstrap| bootstrap.api_key)
        .context("native startup did not publish the test home API key")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?;
    let probe = runtime.block_on(
        client
            .get(format!("{origin}/api/tasks"))
            .bearer_auth(&key)
            .send(),
    )?;
    assert_eq!(
        probe.status(),
        reqwest::StatusCode::NOT_FOUND,
        "the stale Proxy route must return 404 without a worker"
    );
    let upgrade = |url: String| {
        client
            .get(url)
            .bearer_auth(&key)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Key", "AAAAAAAAAAAAAAAAAAAAAA==")
            .header("Sec-WebSocket-Version", "13")
            .send()
    };
    let unclaimed = runtime.block_on(upgrade(format!("{origin}/api/upgrade-probe")))?;
    assert_eq!(unclaimed.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        runtime
            .block_on(upgrade(format!("http://{http}/ws")))?
            .status(),
        reqwest::StatusCode::SWITCHING_PROTOCOLS,
        "the browser door upgrades before closing an unavailable bridge"
    );
    assert_eq!(
        runtime
            .block_on(upgrade(format!("http://{ws}/ws")))?
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "the direct WS door refuses an unavailable bridge before upgrade"
    );
    let (status, protected) = post_json(
        &format!("{origin}/api/admin/shutdown"),
        Some(&key),
        &json!({}),
    )?;
    assert_eq!(
        status, 503,
        "restart-protection provider response: {protected}"
    );
    runtime.block_on(assert_never_dialed(
        &backend_http,
        Duration::from_millis(200),
    ));
    runtime.block_on(assert_never_dialed(&backend_ws, Duration::from_millis(200)));
    assert!(
        !root.path().join(SPAWN_MARKER).exists(),
        "the backend sentinel ran"
    );

    let (status, stopped) = post_json(
        &format!("{origin}/api/admin/shutdown?force=true"),
        Some(&key),
        &json!({}),
    )?;
    assert_eq!(status, 200, "native shutdown response: {stopped}");
    assert!(
        owner.wait_exit("native shutdown")?.success(),
        "shutdown failed: {}",
        owner.diagnostics()
    );
    assert!(
        !pid_file.exists(),
        "the PID claim survived a graceful shutdown"
    );
    for address in [http, ws] {
        let error = TcpStream::connect_timeout(&address, Duration::from_secs(2))
            .expect_err("shutdown left a native listener open");
        assert_eq!(
            error.kind(),
            ErrorKind::ConnectionRefused,
            "{address}: {error}"
        );
    }
    assert!(
        !root.path().join(SPAWN_MARKER).exists(),
        "the backend sentinel ran during shutdown"
    );
    runtime.block_on(assert_never_dialed(
        &backend_http,
        Duration::from_millis(200),
    ));
    runtime.block_on(assert_never_dialed(&backend_ws, Duration::from_millis(200)));
    Ok(())
}
