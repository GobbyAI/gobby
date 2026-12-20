//! The real `gdaemon transcripts check` binary (#26898 P3, S3): a check that cannot run
//! exits 2 and prints its class alone. The pre-configuration sink prints every logging event
//! to stderr, so only the binary shows that nothing on the check path logs.
#![cfg(unix)]

use std::fs;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

/// A database that does not exist on the isolated test hub: unreachable, with the hub's own
/// credentials in its URL. The temporary homes hold the hub id and nothing else.
#[test]
fn an_unreachable_database_prints_its_class_alone_and_exits_2() -> Result<()> {
    let url = database_url_for_tests()?;
    check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let (server, _) = url.rsplit_once('/').context("the URL names a database")?;
    let absent = format!("{server}/absent_{}", Uuid::new_v4().simple());

    let dir = tempfile::tempdir()?;
    let user = dir.path().join("home");
    let gobby = dir.path().join("gobby-home");
    fs::create_dir_all(&user)?;
    fs::create_dir_all(&gobby)?;
    fs::write(gobby.join("machine_id"), Uuid::new_v4().to_string())?;

    let output = Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .args(["transcripts", "check"])
        .env_clear()
        .env("HOME", &user)
        .env("GOBBY_HOME", &gobby)
        .env("GOBBY_DATABASE_URL", &absent)
        .output()?;

    let stderr = String::from_utf8(output.stderr)?;
    ensure!(output.status.code() == Some(2), "exit {:?}", output.status);
    ensure!(stderr == "database unreachable\n", "stderr: {stderr:?}");
    ensure!(output.stdout.is_empty(), "stdout is not empty");
    Ok(())
}
