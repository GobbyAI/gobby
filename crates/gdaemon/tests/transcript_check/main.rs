//! The real `gdaemon transcripts check` binary (#26898 P3, S3): a check that cannot run
//! exits 2 and prints its class alone. The pre-configuration sink prints every logging event
//! to stderr, so only the binary shows that nothing on the check path logs.
#![cfg(unix)]

use std::fs;
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

/// The check binary run against `url`, which reaches the child through its environment alone.
/// The temporary homes hold the hub id and nothing else.
fn check(url: &str) -> Result<Output> {
    let dir = tempfile::tempdir()?;
    let user = dir.path().join("home");
    let gobby = dir.path().join("gobby-home");
    fs::create_dir_all(&user)?;
    fs::create_dir_all(&gobby)?;
    fs::write(gobby.join("machine_id"), Uuid::new_v4().to_string())?;
    Ok(Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .args(["transcripts", "check", "--format", "json"])
        .env_clear()
        .env("HOME", &user)
        .env("GOBBY_HOME", &gobby)
        .env("GOBBY_DATABASE_URL", url)
        .output()?)
}

/// A run database on the isolated test hub, migrated to this build's schema.
fn migrated() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

/// RED 5284: a reachable, migrated hub with no session rows is checked, not refused as
/// unreachable. The check's own pool must be one the hub's pool builder accepts.
#[test]
fn the_transcript_check_reaches_the_hub() -> Result<()> {
    let database = migrated()?;
    let output = check(database.url())?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(
        output.status.code() == Some(0),
        "exit {:?}, stdout: {stdout:?}, stderr: {stderr:?}",
        output.status
    );
    ensure!(stderr.is_empty(), "stderr: {stderr:?}");
    let report: Value = serde_json::from_str(&stdout).context("stdout is the JSON report")?;
    ensure!(
        report == json!({"counts": [], "stale": []}),
        "stdout: {stdout:?}"
    );
    database.teardown()?;
    Ok(())
}

/// A hub no one listens on, named with credentials of its own: the check prints the class
/// alone, with none of the URL's parts.
#[test]
fn an_unreachable_hub_prints_none_of_its_url() -> Result<()> {
    const USER: &str = "fixtureuser5284";
    const PASSWORD: &str = "fixturesecret5284";
    const HOST: &str = "127.0.0.1";
    let output = check(&format!("postgresql://{USER}:{PASSWORD}@{HOST}:1/fixture"))?;
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(output.status.code() == Some(2), "exit {:?}", output.status);
    ensure!(stderr == "database unreachable\n", "stderr: {stderr:?}");
    for part in [USER, PASSWORD, HOST] {
        ensure!(!stderr.contains(part), "stderr: {stderr:?}");
    }
    ensure!(output.stdout.is_empty(), "stdout is not empty");
    Ok(())
}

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
