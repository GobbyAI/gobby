//! backup_tasks cross-lane replay (#26997). The native backup of a literal seed is byte-stable,
//! and native restore of either lane's backup file gives the rows Python's restore gave for the
//! same file and destination (recorded by `scripts/port/record_backup_replay.py`). Synthetic
//! literals only; each row runs on a fresh migrated database on the isolated test hub, and only
//! the ignored recording row writes a fixture.
#![cfg(unix)]

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_tasks::write::backup::{BackupFile, backup, restore};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{
    DbUrlError, GuardMode, HubGuard, check_test_hub, database_url_for_tests,
};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const SEED: &str = include_str!("fixtures/backup_replay/seed.sql");
const SNAPSHOT: &str = include_str!("fixtures/backup_replay/snapshot.sql");
const NATIVE_BACKUP: &str = include_str!("fixtures/backup_replay/native_backup.jsonl");
const PYTHON_BACKUP: &str = include_str!("fixtures/backup_replay/python_backup.jsonl");
const PYTHON_RESTORED: &str = include_str!("fixtures/backup_replay/python_restored.json");

const PROJECT: &str = "5e000000-0000-4000-8000-000000000001";
const FOREIGN_PROJECT: &str = "5e000000-0000-4000-8000-000000000002";
const FOREIGN_TASK: &str = "5e000000-0000-4000-8000-0000000b0001";
const SEEDED_TASKS: usize = 8;

const SEEDED: &[&str] = &["projects", "sessions", "tasks"];
const WITH_SESSIONS: &[&str] = &["projects", "sessions"];
const WITHOUT_SESSIONS: &[&str] = &["projects"];
const LWW: &[&str] = &["projects", "sessions", "tasks", "lww"];

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("gobby-backup-replay-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        // A held files_home root keeps an empty capture directory beside itself.
        if let Some(name) = self.0.file_name() {
            let capture = format!(".{}.gobby-capture", name.to_string_lossy());
            let _ = fs::remove_dir(self.0.with_file_name(capture));
        }
    }
}

fn project() -> Result<Uuid> {
    Ok(Uuid::parse_str(PROJECT)?)
}

/// One labelled block of the seed: from its marker line to the next marker.
fn block(name: &str) -> Result<&'static str> {
    let marker = format!("-- block: {name}\n");
    let start = SEED
        .find(&marker)
        .with_context(|| format!("seed block {name} is missing"))?
        + marker.len();
    let rest = &SEED[start..];
    Ok(rest.find("\n-- block: ").map_or(rest, |end| &rest[..end]))
}

/// Admits `url` only as an allocated isolated test hub, before any connection: GOBBY_TEST_PROTECT=1,
/// then the shared guard (loopback gobby_test on the allocated test ports), whose answer must be
/// test-hub mode. A rehearsal profile is refused.
fn admit_test_hub(url: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<HubGuard> {
    ensure!(
        env("GOBBY_TEST_PROTECT").as_deref() == Some("1"),
        "backup replay runs only with GOBBY_TEST_PROTECT=1"
    );
    let guard = check_test_hub(Some(url), env, None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "backup replay runs only against an allocated test hub, never a rehearsal profile"
    );
    Ok(guard)
}

/// Runs `test` on a fresh migrated database holding exactly the named seed blocks.
fn with_blocks(blocks: &[&str], test: impl AsyncFnOnce(Client, Pool) -> Result<()>) -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let guard = admit_test_hub(&url, &|name| std::env::var(name).ok())?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            for name in blocks {
                client.batch_execute(block(name)?).await?;
            }
            client
                .execute(
                    "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ('backup-replay-fixture', 1, 'fixture')",
                    &[],
                )
                .await?;
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-backup-replay-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new("backup-replay-fixture", 1));
            let result = test(client, pool).await;
            connection.await??;
            result
        });
    database.teardown()?;
    result
}

async fn native_backup(pool: &Pool, home: &Path) -> Result<String> {
    let path = home.join("native.jsonl");
    let count = backup(pool, home, project()?, BackupFile::Explicit(&path)).await?;
    ensure!(
        usize::try_from(count)? == SEEDED_TASKS,
        "native backup wrote {count} tasks"
    );
    Ok(fs::read_to_string(path)?)
}

fn write_private(path: &Path, content: &str) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(content.as_bytes())?;
    Ok(())
}

async fn case_start(client: &Client) -> Result<String> {
    client.batch_execute("SET TIME ZONE 'UTC'").await?;
    Ok(client
        .query_one("SELECT clock_timestamp()::text", &[])
        .await?
        .get(0))
}

async fn snapshot(client: &Client, start: &str) -> Result<Value> {
    let text: String = client
        .query_one(SNAPSHOT, &[&PROJECT, &start])
        .await?
        .get(0);
    Ok(serde_json::from_str(&text)?)
}

type EdgeKey = (String, String, String);

fn edge_key(edge: &Value) -> EdgeKey {
    let field = |name: &str| edge[name].as_str().unwrap_or_default().to_owned();
    (field("task_id"), field("depends_on"), field("dep_type"))
}

/// Fixture contract 1: a pre-existing edge keeps its created_at verbatim, an edge the restore
/// inserted reads `<restored-now>` once it is shown stamped after the case started, every
/// edge id reads `<edge-id>` once the ids are shown unique, and a pre-existing edge the
/// restore dropped is listed under `removed_edges`.
fn masked(before: &Value, mut after: Value) -> Result<Value> {
    let existing: BTreeMap<EdgeKey, Value> = before["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|edge| (edge_key(edge), edge["created_at"].clone()))
        .collect();
    let mut ids = HashSet::new();
    let mut present = BTreeSet::new();
    for edge in after["dependencies"]
        .as_array_mut()
        .context("snapshot has no dependencies")?
    {
        ensure!(ids.insert(edge["id"].to_string()), "duplicate edge id");
        let key = edge_key(edge);
        let fresh = edge["after_start"] == json!(true);
        let object = edge.as_object_mut().context("edge is not an object")?;
        object.remove("after_start");
        object.insert("id".into(), json!("<edge-id>"));
        if !existing.contains_key(&key) {
            ensure!(fresh, "restore-inserted edge {key:?} predates the case");
            object.insert("created_at".into(), json!("<restored-now>"));
        }
        present.insert(key);
    }
    let removed: Vec<Value> = existing
        .keys()
        .filter(|key| !present.contains(*key))
        .map(|(task, depends_on, kind)| json!([task, depends_on, kind]))
        .collect();
    after["removed_edges"] = Value::Array(removed);
    Ok(after)
}

fn recorded_case(key: &str) -> Result<Value> {
    let document: Value = serde_json::from_str(PYTHON_RESTORED)?;
    ensure!(
        document["schema_root_hash"] == json!(schema_identity().root_hash),
        "the schema changed since python_restored.json was recorded; re-run both recorders"
    );
    document["cases"]
        .get(key)
        .cloned()
        .with_context(|| format!("python_restored.json has no case {key}"))
}

/// Native restore of `file` into a database holding `blocks`, against Python's snapshot of
/// the same restore.
fn native_restore_matches(blocks: &[&str], file: &'static str, key: &str) -> Result<()> {
    let recorded = recorded_case(key)?;
    with_blocks(blocks, async |client, pool| {
        let home = Scratch::new()?;
        let path = home.0.join("tasks.jsonl");
        write_private(&path, file)?;
        let start = case_start(&client).await?;
        let before = snapshot(&client, &start).await?;
        restore(&pool, &home.0, project()?, BackupFile::Explicit(&path)).await?;
        let after = masked(&before, snapshot(&client, &start).await?)?;
        // Map equality ignores key order: jsonb and the recorded file order keys differently.
        assert!(
            after == recorded,
            "native restore differs from Python's {key}\nnative: {}\npython: {}",
            serde_json::to_string_pretty(&after)?,
            serde_json::to_string_pretty(&recorded)?
        );
        Ok(())
    })
}

fn records(content: &str) -> Result<Vec<Value>> {
    Ok(content
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?)
}

/// A rehearsal profile the shared guard accepts is refused here before any connection: nothing
/// listens on its port, and the refusal comes from the admission alone.
#[test]
fn a_rehearsal_profile_is_refused_before_any_connection() -> Result<()> {
    let scratch = Scratch::new()?;
    let home = scratch.0.join("rehearsal-home");
    fs::create_dir(&home)?;
    let profile = scratch.0.join("rehearsal-profile.json");
    let body = json!({
        "gobby_home": home.display().to_string(),
        "postgres_host": "127.0.0.1",
        "postgres_system_identifier": "7000000000000000001",
        "services": {"postgres": {"port": 61503}},
    });
    write_private(&profile, &body.to_string())?;
    let profile = profile.display().to_string();
    let env = |name: &str| match name {
        "GOBBY_TEST_PROTECT" => Some("1".to_owned()),
        "GOBBY_HUB_REHEARSAL_PROFILE" => Some(profile.clone()),
        _ => None,
    };
    let url = "postgresql://gobby_test:gobby_test@127.0.0.1:61503/gobby_test";
    assert_eq!(
        check_test_hub(Some(url), &env, None)?.mode,
        GuardMode::Rehearsal,
        "the shared guard alone accepts the profile"
    );
    let refused = admit_test_hub(url, &env).expect_err("the fixture refuses a rehearsal profile");
    assert!(
        refused.to_string().contains("never a rehearsal profile"),
        "{refused}"
    );
    Ok(())
}

#[test]
#[ignore = "writes native_backup.jsonl: run with --ignored and BACKUP_REPLAY_RECORD=1"]
fn record_native_backup_fixture() -> Result<()> {
    ensure!(
        std::env::var("BACKUP_REPLAY_RECORD").as_deref() == Ok("1"),
        "set BACKUP_REPLAY_RECORD=1 to record"
    );
    ensure!(
        std::env::var_os("DATABASE_URL").is_some(),
        "recording needs the isolated hub DATABASE_URL"
    );
    with_blocks(SEEDED, async |_client, pool| {
        let home = Scratch::new()?;
        let content = native_backup(&pool, &home.0).await?;
        let target = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/backup_replay/native_backup.jsonl");
        fs::write(target, content)?;
        Ok(())
    })
}

#[test]
fn native_backup_of_the_seed_matches_its_recorded_file() -> Result<()> {
    with_blocks(SEEDED, async |_client, pool| {
        let home = Scratch::new()?;
        assert_eq!(native_backup(&pool, &home.0).await?, NATIVE_BACKUP);
        Ok(())
    })
}

#[test]
fn python_backup_of_the_seed_matches_native_backup() -> Result<()> {
    assert_eq!(records(PYTHON_BACKUP)?.len(), SEEDED_TASKS);
    // The two lanes' files were byte-identical when recorded.
    assert_eq!(PYTHON_BACKUP, NATIVE_BACKUP);
    Ok(())
}

#[test]
fn native_restore_of_pythons_backup_into_an_empty_project_with_sessions_matches_python()
-> Result<()> {
    native_restore_matches(WITH_SESSIONS, PYTHON_BACKUP, "python_into_empty_sessions")
}

#[test]
fn native_restore_of_pythons_backup_into_an_empty_project_without_sessions_matches_python()
-> Result<()> {
    native_restore_matches(
        WITHOUT_SESSIONS,
        PYTHON_BACKUP,
        "python_into_empty_no_sessions",
    )
}

#[test]
fn native_restore_of_its_own_backup_into_an_empty_project_with_sessions_matches_python()
-> Result<()> {
    native_restore_matches(WITH_SESSIONS, NATIVE_BACKUP, "native_into_empty_sessions")
}

#[test]
fn native_restore_of_its_own_backup_into_an_empty_project_without_sessions_matches_python()
-> Result<()> {
    native_restore_matches(
        WITHOUT_SESSIONS,
        NATIVE_BACKUP,
        "native_into_empty_no_sessions",
    )
}

#[test]
fn native_restore_of_pythons_backup_over_the_seed_keeps_local_newer_rows_and_seq_metadata()
-> Result<()> {
    native_restore_matches(LWW, PYTHON_BACKUP, "python_lww")
}

#[test]
fn native_restore_of_its_own_backup_over_the_seed_keeps_local_newer_rows_and_seq_metadata()
-> Result<()> {
    native_restore_matches(LWW, NATIVE_BACKUP, "native_lww")
}

#[test]
fn the_foreign_projects_task_is_in_neither_backup() -> Result<()> {
    for content in [PYTHON_BACKUP, NATIVE_BACKUP] {
        let records = records(content)?;
        assert_eq!(records.len(), SEEDED_TASKS);
        for record in &records {
            assert_eq!(record["project_id"], PROJECT);
            assert_ne!(record["id"], FOREIGN_TASK);
        }
        assert!(!content.contains(FOREIGN_PROJECT));
    }
    Ok(())
}
