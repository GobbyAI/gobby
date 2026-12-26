//! `gdaemon handoff-guard`.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use crate::common::fixture_isolation::{FixtureRoot, isolated_command};
use crate::fixture_database::ready_database;

fn command(root: &FixtureRoot) -> Command {
    let mut command = Command::from(isolated_command(
        Path::new(env!("CARGO_BIN_EXE_gdaemon")),
        root.path(),
    ));
    command.arg("handoff-guard").kill_on_drop(true);
    command
}

async fn run(root: &FixtureRoot) -> Result<Output> {
    Ok(timeout(Duration::from_secs(20), command(root).output()).await??)
}

async fn client(url: &str) -> Result<Client> {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}

fn machine(root: &FixtureRoot) -> Result<Uuid> {
    Ok(std::fs::read_to_string(root.path().join("machine_id"))?
        .trim()
        .parse()?)
}

async fn seed_marker(client: &Client, machine: Uuid, attempt: &str) -> Result<Uuid> {
    let owner = Uuid::new_v4();
    let project = Uuid::new_v4();
    let session = Uuid::new_v4();
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1, 'guard@example.test', 'Fixture', 'fixture')",
            &[&owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, hostname, os, owner_user_id) \
             VALUES ($1, 'guard-fixture', 'Fixture', $2)",
            &[&machine, &owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'handoff-fixture')",
            &[&project],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) \
             VALUES ($1, $2, $3, 'codex', $4, 7, 'active')",
            &[&session, &session.to_string(), &machine, &project],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2::text::jsonb)",
            &[
                &session,
                &json!({"set_handoff_pending": {
                    "attempt_id": attempt,
                    "clear_session": false,
                    "created_at": OffsetDateTime::now_utc().format(&Rfc3339)?,
                }})
                .to_string(),
            ],
        )
        .await?;
    Ok(session)
}

async fn lock_is_free(client: &Client, machine: Uuid) -> Result<bool> {
    let key = format!("gobby:handoff-shutdown:{machine}");
    Ok(client
        .query_one(
            "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await?
        .get(0))
}

#[tokio::test]
async fn markers_decide_the_exit() -> Result<()> {
    let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
        return Ok(());
    };
    let root = FixtureRoot::new(database.url());
    let machine = machine(&root)?;
    let client = client(database.url()).await?;

    let clear = run(&root).await?;
    assert!(
        clear.status.success(),
        "a clear hub permits shutdown: {clear:?}"
    );
    assert!(lock_is_free(&client, machine).await?);

    let session = seed_marker(&client, machine, "fixture-attempt").await?;
    let blocked = run(&root).await?;
    assert!(!blocked.status.success());
    let stderr = String::from_utf8(blocked.stderr)?;
    assert!(
        stderr.contains("Unresolved set_handoff in session(s) handoff-fixture#7 (fixture-attempt)")
    );
    assert!(lock_is_free(&client, machine).await?);

    client
        .execute(
            "UPDATE session_variables SET variables = jsonb_set(variables, \
             '{set_handoff_pending,attempt_id}', to_jsonb($2::text)) WHERE session_id = $1",
            &[&session, &"fixture\x1b[2J"],
        )
        .await?;
    let blocked = run(&root).await?;
    assert!(!blocked.status.success());
    let stderr = String::from_utf8(blocked.stderr)?;
    assert!(stderr.contains(r"handoff-fixture#7 (fixture\u{1b}[2J)"));
    assert!(!stderr.contains('\x1b'));
    assert!(lock_is_free(&client, machine).await?);

    let expired = (OffsetDateTime::now_utc() - time::Duration::minutes(31)).format(&Rfc3339)?;
    client
        .execute(
            "UPDATE session_variables SET variables = jsonb_set(variables, \
             '{set_handoff_pending,created_at}', to_jsonb($2::text)) WHERE session_id = $1",
            &[&session, &expired],
        )
        .await?;
    assert!(
        run(&root).await?.status.success(),
        "an expired marker permits shutdown"
    );
    assert!(lock_is_free(&client, machine).await?);
    Ok(())
}

#[tokio::test]
async fn wait_returns_when_the_marker_clears() -> Result<()> {
    let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
        return Ok(());
    };
    let root = FixtureRoot::new(database.url());
    let machine = machine(&root)?;
    let client = client(database.url()).await?;
    let session = seed_marker(&client, machine, "fixture\x1b[2J").await?;

    let mut child = command(&root)
        .arg("--wait")
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = BufReader::new(child.stderr.take().expect("piped stderr")).lines();
    let line = timeout(Duration::from_secs(20), stderr.next_line()).await??;
    let line = line.context("missing wait notice")?;
    assert!(line.starts_with("Waiting for handoff completion:"));
    assert!(line.contains(r"handoff-fixture#7 (fixture\u{1b}[2J)"));
    assert!(!line.contains('\x1b'));
    assert!(
        lock_is_free(&client, machine).await?,
        "a waiting command releases the lock between attempts"
    );
    client
        .execute(
            "DELETE FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?;
    assert!(
        timeout(Duration::from_secs(20), child.wait())
            .await??
            .success()
    );
    assert!(lock_is_free(&client, machine).await?);
    Ok(())
}

#[tokio::test]
async fn a_failed_read_refuses_and_frees_the_lock() -> Result<()> {
    let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
        return Ok(());
    };
    let root = FixtureRoot::new(database.url());
    let machine = machine(&root)?;
    let client = client(database.url()).await?;
    client
        .batch_execute("ALTER TABLE session_variables RENAME TO unavailable_session_variables")
        .await?;

    let failed_read = timeout(
        Duration::from_secs(20),
        command(&root).arg("--wait").output(),
    )
    .await??;
    assert!(!failed_read.status.success());
    let stderr = String::from_utf8(failed_read.stderr)?;
    assert!(!stderr.contains(database.url()) && !stderr.contains(&root.database_port.to_string()));
    assert!(stderr.trim() == "Unable to check for pending handoffs");
    assert!(lock_is_free(&client, machine).await?);

    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let unreachable = FixtureRoot::through(database.url(), listener.local_addr()?.port());
    let failed_connect = run(&unreachable).await?;
    assert!(!failed_connect.status.success());
    let stderr = String::from_utf8(failed_connect.stderr)?;
    assert!(
        !stderr.contains(database.url())
            && !stderr.contains(&unreachable.database_port.to_string())
    );
    assert!(stderr.trim() == "Unable to check for pending handoffs");
    Ok(())
}
