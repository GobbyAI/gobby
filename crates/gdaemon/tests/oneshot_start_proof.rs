//! `gdaemon start-proof`.

#![cfg(unix)]

use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use gobby_daemon::nodes::agents::sandbox::runtime::SRT_VERSION;

use super::common::fixture_isolation::isolated_command;

const ADMISSION_REFUSAL: &str =
    "spawned_agent_refused: spawned agents may not stop or start the daemon";

#[test]
fn callers_are_admitted_first() -> anyhow::Result<()> {
    let stderr = run_marked_caller("GOBBY_AGENT_API_TOKEN")?;
    assert!(
        stderr.contains(ADMISSION_REFUSAL),
        "the token-marked caller must receive the admission refusal: {stderr}"
    );
    Ok(())
}

#[test]
fn agent_run_callers_are_admitted_first() -> anyhow::Result<()> {
    let stderr = run_marked_caller("GOBBY_AGENT_RUN_ID")?;
    assert!(
        stderr.contains(ADMISSION_REFUSAL),
        "the run-marked caller must receive the admission refusal: {stderr}"
    );
    Ok(())
}

fn run_marked_caller(marker: &str) -> anyhow::Result<String> {
    let home = tempfile::tempdir()?;
    let hub = TcpListener::bind("127.0.0.1:0")?;
    hub.set_nonblocking(true)?;
    let database_url = format!("postgresql://gobby_test@{}/gobby_test", hub.local_addr()?);
    let bootstrap = home.path().join("bootstrap.yaml");
    fs::write(
        &bootstrap,
        format!("mode: standalone\ndatabase_url: {database_url}\n"),
    )?;
    fs::set_permissions(&bootstrap, Permissions::from_mode(0o600))?;
    let runner = home
        .path()
        .join("tools/srt")
        .join(SRT_VERSION)
        .join("runner.mjs");
    fs::create_dir_all(runner.parent().expect("runner parent"))?;
    let drift = b"fixture runner must survive a refused proof\n";
    fs::write(&runner, drift)?;

    let mut child = isolated_command(Path::new(env!("CARGO_BIN_EXE_gdaemon")), home.path());
    child
        .arg("start-proof")
        .env(marker, "start-proof-test-marker")
        .env("GOBBY_DATABASE_URL", &database_url)
        .env("GOBBY_NATIVE_BIN_DIR", home.path().join("bin"));
    let output = Command::from_std(child)
        .timeout(Duration::from_secs(15))
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(1),
        "the {marker} caller must be refused"
    );
    assert!(output.stdout.is_empty(), "refusals belong on stderr");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!stderr.contains("start-proof-test-marker"));
    assert_eq!(fs::read(&runner)?, drift);
    // The listener records any connection through the child's bounded run.
    assert!(
        matches!(hub.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
        "the refused child must finish without connecting to the hub"
    );
    Ok(stderr)
}
