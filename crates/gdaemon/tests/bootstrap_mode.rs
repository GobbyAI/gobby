//! `gdaemon serve` against bootstrap files of each mode.

#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use assert_cmd::Command;
use gobby_daemon::lifecycle::pid_file::{
    SERVICE_LAUNCH_ENV, SERVICE_NONCE_ENV, reserve_service_start,
};
use gobby_test_support::full_daemon::{checkout_python, test_hub_url_or_skip};
use gobby_test_support::hub_guard::check_test_hub;
use gobby_test_support::ports::daemon_ports;
use serde_json::{Value, json};

use crate::common::fixture_isolation::{MACHINE_ID, fixture_command, isolated_command};

const INSTALL_BOOTSTRAP: &str = r#"
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from gobby.cli.install_setup import ensure_daemon_config
from gobby.config.bootstrap_io import read_bootstrap_yaml, write_bootstrap_yaml

home = Path(os.environ['GOBBY_HOME'])
# Read the installer defaults from a separate bootstrap. The live writer
# deliberately refuses to replace the credentials of an existing file.
with TemporaryDirectory(dir=home) as staging_home:
    with patch.dict(os.environ, GOBBY_HOME=staging_home):
        path = Path(ensure_daemon_config(files_home=home / 'files')['path'])
        record = read_bootstrap_yaml(path)
fields = json.loads(os.environ['GOBBY_TEST_BOOTSTRAP_FIELDS'])
if fields.get('datastore_mode') == 'remote':
    record.pop('database_url', None)
    record.pop('files_home', None)
record.update(fields)
write_bootstrap_yaml(home / 'bootstrap.yaml', record)
"#;

fn write_bootstrap(path: &Path, contents: &str, mode: u32) -> anyhow::Result<()> {
    fs::write(path, contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[test]
fn an_open_bootstrap_refuses_before_the_bind() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    write_bootstrap(
        &home.path().join("bootstrap.yaml"),
        &format!("mode: standalone\nbind_host: 127.0.0.1\ndaemon_port: {port}\n"),
        0o644,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .arg("serve")
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_TEST_PROTECT", "1")
        .timeout(Duration::from_secs(10))
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        !output.status.success(),
        "serve accepted mode 0644: {stderr}"
    );
    assert!(
        stderr.contains(
            "bootstrap.yaml permissions must be 0600 (owner read/write only): file has 0o644"
        ),
        "the permissions refusal must precede the occupied socket: {stderr}"
    );
    assert!(!home.path().join("gobby.pid").exists());
    Ok(())
}

#[tokio::test]
async fn a_private_bootstrap_serves() -> Result<()> {
    let home = serve_node_with_installed_bootstrap().await?;
    let mode = fs::metadata(home.path().join("bootstrap.yaml"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    Ok(())
}

fn installed_bootstrap(home: &Path, fields: Value) -> Result<()> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::create_dir(home.join("files"))?;
    let output = isolated_command(&checkout_python(&repo), home)
        .args(["-c", INSTALL_BOOTSTRAP])
        .env("GOBBY_TEST_BOOTSTRAP_FIELDS", fields.to_string())
        .output()?;
    ensure!(
        output.status.success(),
        "installer bootstrap exited with {}",
        output.status
    );
    let mode = fs::metadata(home.join("bootstrap.yaml"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    Ok(())
}

async fn start_and_stop(home: &Path, http: u16, backend: Option<&str>, node: bool) -> Result<()> {
    let marker = home.join("backend-started");
    if marker.is_file() {
        fs::remove_file(&marker)?;
    }
    let reservation = backend
        .map(|backend| reserve_service_start(&home.join("gobby.pid"), backend))
        .transpose()?;
    let mut command = fixture_command(Path::new(env!("CARGO_BIN_EXE_gdaemon")), home);
    command
        .arg("serve")
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(reservation) = &reservation {
        command
            .env(SERVICE_LAUNCH_ENV, "1")
            .env(SERVICE_NONCE_ENV, &reservation.nonce_path);
    }
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()?;
    let pid = i32::try_from(child.id().context("gdaemon child has no PID")?)?;
    let ready = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("gdaemon exited before serving: {status}");
            }
            if (node || marker.is_file())
                && tokio::net::TcpStream::connect(("127.0.0.1", http))
                    .await
                    .is_ok()
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let converted = reservation
        .as_ref()
        .is_none_or(|value| !value.nonce_path.exists());
    if child.try_wait()?.is_none() {
        // SAFETY: this PID is the still-running child spawned above.
        let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
        match tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
            Ok(status) => {
                status?;
            }
            Err(_) => {
                // SAFETY: the test put the still-running child in its own process group.
                let _ = unsafe { libc::killpg(pid, libc::SIGKILL) };
                child.wait().await?;
                anyhow::bail!("gdaemon did not stop after SIGTERM");
            }
        }
    }
    ready.context("gdaemon did not bind the installer bootstrap's HTTP port")??;
    ensure!(converted, "gdaemon did not consume the service reservation");
    ensure!(
        !node || !marker.exists(),
        "a node launched the local worker"
    );
    Ok(())
}

async fn serve_node_with_installed_bootstrap() -> Result<tempfile::TempDir> {
    let ports = daemon_ports(100)?.context("no free node ports")?;
    let node = tempfile::tempdir()?;
    installed_bootstrap(
        node.path(),
        json!({
            "datastore_mode": "remote",
            "hub_daemon_url": "http://127.0.0.1:1",
            "api_key": "node-test-key",
            "daemon_port": ports.http,
            "websocket_port": ports.websocket,
        }),
    )?;
    start_and_stop(node.path(), ports.http, None, true)
        .await
        .context("node startup")?;
    Ok(node)
}

#[test]
fn supported_starts_pass() -> Result<()> {
    let env = |name: &str| std::env::var(name).ok();
    let Some(hub) = test_hub_url_or_skip(&env) else {
        return Ok(());
    };
    ensure!(
        env("GOBBY_TEST_PROTECT").as_deref() == Some("1"),
        "test protection required"
    );
    let database =
        crate::fixture_database::migrated_database(&check_test_hub(Some(&hub), &env, None)?)?;
    // Install one owner. The fixture worker does not use Qdrant or FalkorDB.
    gobby_core::postgres::connect_readwrite_without_grant(database.url())?.batch_execute(
        "INSERT INTO users (id, email, name, password_hash)
             VALUES (gen_random_uuid(), 'bootstrap-fixture@example.test', 'Fixture', 'fixture');
         INSERT INTO config_store (key, value) VALUES ('test_mode', 'true')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;",
    )?;
    let ports = daemon_ports(100)?.context("no free daemon ports")?;
    let home = tempfile::tempdir()?;
    fs::write(home.path().join("machine_id"), MACHINE_ID)?;
    installed_bootstrap(
        home.path(),
        json!({
            "database_url": database.url(),
            "bind_host": "127.0.0.1",
            "daemon_port": ports.http,
            "websocket_port": ports.websocket,
        }),
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            for (form, backend) in [
                ("direct", None),
                ("restart", None),
                ("launchd", Some("launchd")),
                ("systemd", Some("systemd")),
            ] {
                start_and_stop(home.path(), ports.http, backend, false)
                    .await
                    .with_context(|| format!("{form} startup"))?;
            }

            drop(serve_node_with_installed_bootstrap().await?);
            Ok(())
        })
}

#[test]
fn the_checked_file_is_the_parsed_file() -> anyhow::Result<()> {
    use gobby_daemon::serve::bootstrap_mode::parse_opened_bootstrap;

    let home = tempfile::tempdir()?;
    let path = home.path().join("bootstrap.yaml");
    let replacement = home.path().join("bootstrap.next");
    write_bootstrap(&path, "daemon_port: 19201\n", 0o600)?;
    let original = fs::File::open(&path)?;
    write_bootstrap(&replacement, "daemon_port: 19202\n", 0o644)?;
    fs::rename(&replacement, &path)?;
    let bootstrap = parse_opened_bootstrap(original, &path)?.expect("original bootstrap mapping");
    assert_eq!(bootstrap.daemon_port, 19201);

    let opened_public_file = fs::File::open(&path)?;
    write_bootstrap(&replacement, "daemon_port: 19203\n", 0o600)?;
    fs::rename(&replacement, &path)?;
    let refusal = parse_opened_bootstrap(opened_public_file, &path)
        .expect_err("the open file's mode was 0644");
    assert_eq!(
        refusal.to_string(),
        "bootstrap.yaml permissions must be 0600 (owner read/write only): file has 0o644"
    );
    Ok(())
}
