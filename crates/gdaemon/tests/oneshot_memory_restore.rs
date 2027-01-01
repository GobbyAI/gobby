//! Caller-local memory restore against a private, migrated database.

use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::deployment::deployment_token;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::lease::{ActiveDaemonLease, LeaseMode};
use gobby_test_support::database::RunDatabase;
use serde_json::json;
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

use super::fixture_database::ready_database;
use super::oneshot_content_sync::{assert_succeeded, write_bootstrap};

const MACHINE: &str = "ab140000-0000-4000-8000-000000000001";
const PROJECT: &str = "ab140000-0000-4000-8000-000000000002";
const MEMORY: &str = "ab140000-0000-4000-8000-000000000003";
const SECOND_MEMORY: &str = "ab140000-0000-4000-8000-000000000004";
const SECOND_PROJECT: &str = "ab140000-0000-4000-8000-000000000005";
const CONTENT: &str = "Memory from the caller's JSONL file";
const BOUND: Duration = Duration::from_secs(15);

struct RestoreFixture {
    pool: Arc<Pool>,
    home: TempDir,
    database: RunDatabase,
}

impl RestoreFixture {
    async fn new() -> Result<Self> {
        let database =
            tokio::task::spawn_blocking(|| ready_database().expect("isolated test hub")).await?;
        let home = tempfile::tempdir()?;
        write_bootstrap(home.path(), database.url())?;
        std::fs::write(home.path().join("machine_id"), MACHINE)?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-restore-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        pool.get()
            .await?
            .execute(
                "INSERT INTO projects (id, name) VALUES
                 ($1::text::uuid, 'restore fixture'), ($2::text::uuid, 'other restore fixture')",
                &[&PROJECT, &SECOND_PROJECT],
            )
            .await?;
        let rows: String = [(MEMORY, PROJECT), (SECOND_MEMORY, SECOND_PROJECT)]
            .into_iter()
            .map(|(id, project_id)| {
                let row = json!({
                    "id": id, "project_id": project_id, "is_global": false, "type": "fact",
                    "content": CONTENT, "source": "user", "tags": [],
                    "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
                });
                format!("{row}\n")
            })
            .collect();
        std::fs::write(home.path().join("memories.jsonl"), rows)?;
        Ok(Self {
            pool,
            home,
            database,
        })
    }

    fn lease(&self) -> Result<ActiveDaemonLease> {
        ActiveDaemonLease::new(
            Arc::clone(&self.pool),
            MACHINE,
            &deployment_token(self.home.path()),
            LeaseMode::Standalone,
        )
    }

    fn start_restore(&self) -> Result<Child> {
        Ok(Command::new(env!("CARGO_BIN_EXE_gdaemon"))
            .env_clear()
            .env("HOME", self.home.path())
            .env("GOBBY_HOME", self.home.path())
            .env("GOBBY_TEST_PROTECT", "1")
            .env("DATABASE_URL", self.database.url())
            .env("GOBBY_DATABASE_URL", self.database.url())
            .current_dir(self.home.path())
            .args(["memory-restore", "--input"])
            .arg(self.home.path().join("memories.jsonl"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?)
    }

    async fn restored_records(&self) -> Result<Vec<(String, String, bool)>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT project_id::text, content, vector_needs_reindex FROM memories
                 WHERE id IN ($1::text::uuid, $2::text::uuid) ORDER BY id",
                &[&MEMORY, &SECOND_MEMORY],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    }

    async fn wait_for_blocked(&self, child: &mut Child, blocker: i32) -> Result<()> {
        let observer = self.pool.get().await?;
        timeout(BOUND, async {
            loop {
                ensure!(
                    child.try_wait()?.is_none(),
                    "memory-restore exited before reaching the database write boundary"
                );
                let blocked = observer
                    .query_one(
                        "SELECT EXISTS (SELECT FROM pg_stat_activity
                         WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&blocker],
                    )
                    .await?
                    .get::<_, bool>(0);
                if blocked {
                    return Ok(());
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("memory-restore did not reach the database write boundary")?
    }
}

async fn finish(child: Child) -> Result<Output> {
    Ok(timeout(BOUND, child.wait_with_output())
        .await
        .context("memory-restore did not exit")??)
}

#[tokio::test]
async fn local_restore_reads_the_literal_selected_bootstrap() -> Result<()> {
    let home = tempfile::tempdir()?;
    let input = home.path().join("empty.jsonl");
    let selected = home.path().join("selected bootstrap.yaml");
    std::fs::write(&input, "")?;
    std::fs::write(home.path().join("bootstrap.yaml"), "mode: standalone\n")?;
    std::fs::write(&selected, "not: [valid YAML\n")?;

    let mut command = Command::new(env!("CARGO_BIN_EXE_gdaemon"));
    command
        .env_clear()
        .env("HOME", home.path())
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(home.path())
        .args(["memory-restore", "--input"])
        .arg(&input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let default = finish(command.spawn()?).await?;
    assert_eq!(default.status.code(), Some(1));
    let stderr = std::str::from_utf8(&default.stderr)?;
    assert!(
        stderr.contains("bootstrap.yaml has no database_url"),
        "{stderr}"
    );

    command.env(gobby_core::bootstrap::BOOTSTRAP_PATH_ENV, &selected);
    let selected = finish(command.spawn()?).await?;
    assert_eq!(selected.status.code(), Some(1));
    let stderr = std::str::from_utf8(&selected.stderr)?;
    assert!(
        stderr.contains("the local hub bootstrap could not be read"),
        "{stderr}"
    );
    Ok(())
}

#[tokio::test]
async fn restores_with_the_daemon_stopped_and_releases_the_lease() -> Result<()> {
    let fixture = RestoreFixture::new().await?;
    let mut next_daemon = fixture.lease()?;
    assert!(next_daemon.owner().await?.is_none());
    assert!(fixture.restored_records().await?.is_empty());

    let output = finish(fixture.start_restore()?).await?;

    assert_succeeded(&output);
    assert_eq!(output.stdout, b"2\n");
    assert_eq!(
        fixture.restored_records().await?,
        [
            (PROJECT.to_owned(), CONTENT.to_owned(), true),
            (SECOND_PROJECT.to_owned(), CONTENT.to_owned(), true),
        ]
    );
    assert!(next_daemon.try_acquire().await?);
    next_daemon.release().await?;
    Ok(())
}

#[tokio::test]
async fn restores_beside_the_daemon_without_replacing_its_lease() -> Result<()> {
    let fixture = RestoreFixture::new().await?;
    let mut daemon = fixture.lease()?;
    assert!(daemon.try_acquire().await?);
    let epoch = daemon.fence().expect("active daemon fence").epoch;
    assert!(fixture.restored_records().await?.is_empty());

    let output = finish(fixture.start_restore()?).await?;

    assert_succeeded(&output);
    assert_eq!(output.stdout, b"2\n");
    assert_eq!(
        fixture.restored_records().await?,
        [
            (PROJECT.to_owned(), CONTENT.to_owned(), true),
            (SECOND_PROJECT.to_owned(), CONTENT.to_owned(), true),
        ]
    );
    daemon.heartbeat().await?;
    assert_eq!(daemon.fence().expect("unchanged daemon fence").epoch, epoch);
    assert!(!fixture.lease()?.try_acquire().await?);
    daemon.release().await?;
    Ok(())
}

#[tokio::test]
async fn refuses_every_row_if_the_observed_epoch_is_replaced() -> Result<()> {
    let fixture = RestoreFixture::new().await?;
    let mut daemon = fixture.lease()?;
    assert!(daemon.try_acquire().await?);
    let fence = daemon.write_fence().expect("active daemon fence");
    let mut blocker = fixture.pool.get().await?;
    let transaction = blocker.transaction().await?;
    transaction
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&fence.key()])
        .await?;
    let pid: i32 = transaction
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let mut restore = fixture.start_restore()?;
    fixture.wait_for_blocked(&mut restore, pid).await?;

    daemon.release().await?;
    let mut replacement = fixture.lease()?;
    assert!(replacement.try_acquire().await?);
    transaction.commit().await?;
    let output = finish(restore).await?;

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("stale"));
    assert!(fixture.restored_records().await?.is_empty());
    replacement.release().await?;
    Ok(())
}

#[tokio::test]
async fn a_crashed_restore_does_not_strand_the_daemon_lease() -> Result<()> {
    let fixture = RestoreFixture::new().await?;
    let mut blocker = fixture.pool.get().await?;
    let transaction = blocker.transaction().await?;
    transaction
        .batch_execute("LOCK TABLE memories IN SHARE MODE")
        .await?;
    let pid: i32 = transaction
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let mut restore = fixture.start_restore()?;
    fixture.wait_for_blocked(&mut restore, pid).await?;
    let mut next_daemon = fixture.lease()?;
    assert!(!next_daemon.try_acquire().await?);
    let restore_owner = next_daemon
        .owner()
        .await?
        .context("blocked restore did not own the daemon lease")?;

    restore.kill().await?;
    transaction.rollback().await?;

    // Join PostgreSQL's lock wait if the killed process's backend is still closing.
    let observer = blocker.transaction().await?;
    observer
        .query_one(
            "SELECT set_config('lock_timeout', $1, true)",
            &[&format!("{}ms", BOUND.as_millis())],
        )
        .await?;
    observer
        .query(
            "SELECT pg_advisory_xact_lock(classid::integer, objid::integer)
             FROM pg_locks WHERE pid = $1 AND locktype = 'advisory'
               AND objsubid = 2 AND granted",
            &[&restore_owner.pid],
        )
        .await
        .context("the crashed restore stranded the daemon lease")?;
    observer.commit().await?;
    let _lifetime = next_daemon
        .begin_lifetime(None)
        .await?
        .context("a successor could not acquire the freed daemon lease")?;

    assert!(fixture.restored_records().await?.is_empty());
    next_daemon.release().await?;
    Ok(())
}
