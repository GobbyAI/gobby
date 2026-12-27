//! `gdaemon postgres-admin`.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::time::Duration;

use assert_cmd::Command;

#[test]
fn callers_are_admitted_first() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let hub = TcpListener::bind("127.0.0.1:0")?;
    hub.set_nonblocking(true)?;
    let url = format!("postgresql://fixture@{}/admission", hub.local_addr()?);

    let output = Command::cargo_bin("gdaemon")?
        .args(["postgres-admin", "scoped-roles"])
        .current_dir(home.path())
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_DATABASE_URL", &url)
        .env("DATABASE_URL", &url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_AGENT_RUN_ID", "fixture-spawned-seat")
        .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .timeout(Duration::from_secs(15))
        .output()?;

    assert!(!output.status.success(), "the spawned seat was admitted");
    assert!(
        std::str::from_utf8(&output.stderr)?.contains("spawned_agent_refused"),
        "the admission refusal did not reach stderr"
    );
    assert!(
        output.stdout.is_empty(),
        "refusal returned a status payload"
    );
    assert!(
        matches!(hub.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
        "the command tried to connect before admitting the caller"
    );
    Ok(())
}
