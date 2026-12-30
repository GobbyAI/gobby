//! Admission at the hidden password reset process entry point.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::time::Duration;

use anyhow::Result;
use assert_cmd::Command;

#[test]
fn auth_credentials_refuses_spawned_caller_before_opening_hub() -> Result<()> {
    let home = tempfile::tempdir()?;
    let hub = TcpListener::bind("127.0.0.1:0")?;
    hub.set_nonblocking(true)?;
    let url = format!("postgresql://fixture@{}/credentials", hub.local_addr()?);
    let output = Command::cargo_bin("gdaemon")?
        .arg("auth-credentials")
        .current_dir(home.path())
        .env_clear()
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_DATABASE_URL", &url)
        .env("DATABASE_URL", &url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_AGENT_RUN_ID", "fixture-spawned-seat")
        .timeout(Duration::from_secs(15))
        .output()?;

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(std::str::from_utf8(&output.stderr)?.contains("spawned_agent_refused"));
    assert!(matches!(hub.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
    Ok(())
}
