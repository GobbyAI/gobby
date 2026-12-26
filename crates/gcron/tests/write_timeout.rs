//! How long a fenced cron write may wait for a lock, and what one that gave up leaves behind.
#![allow(dead_code)]

mod support;

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::deployment::terminal_fence_key;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_cron::admission::{AdmissionOwner, ManualAdmission, admit_manual};
use gobby_cron::jobs::Jobs;
use gobby_cron::output_files::OutputFiles;
use gobby_cron::scheduler::{Scheduler, SchedulerConfig};
use support::{TestDb, fixed_now, seed_job};
use tokio::time::{Instant, sleep, timeout};
use tokio_postgres::Client;
use uuid::Uuid;

const TOKEN: &str = "cron-job-fence";
const ADMISSION: &str = "SELECT pg_advisory_xact_lock(hashtext('cron_run_admission'))";
/// The 2 s a write has, and plenty for a loaded machine: the held locks never end by themselves.
const WITHIN: Duration = Duration::from_secs(10);
/// How long one takeover attempt waits.
const TAKEOVER: Duration = Duration::from_secs(5);

async fn open() -> Result<(TestDb, AdmissionOwner)> {
    let db = TestDb::open()
        .await?
        .context("requires isolated test hub")?;
    let [user, machine] = [Uuid::new_v4(), Uuid::new_v4()];
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'write-timeout@example.invalid', 'Cron fixture', 'fixture')",
            &[&user],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    let owner = AdmissionOwner {
        machine_id: machine,
        scheduler_owner: Uuid::new_v4(),
        max_concurrent_jobs: 5,
    };
    Ok((db, owner))
}

async fn job(db: &TestDb, name: &str, system: bool, due: DateTime<Utc>) -> Result<Uuid> {
    let id = Uuid::new_v4();
    seed_job(&db.client, id, db.project, name, system, due).await?;
    Ok(id)
}

/// Another session holding the locks `sql` takes until it is dropped or rolled back.
async fn hold(db: &TestDb, sql: &str) -> Result<Client> {
    let holder = db.connect().await?;
    holder.batch_execute(&format!("BEGIN; {sql}")).await?;
    Ok(holder)
}

fn job_row(job: Uuid) -> String {
    format!("SELECT 1 FROM cron_jobs WHERE id = '{job}' FOR UPDATE")
}

/// Returns once a session of this database waits for a lock.
async fn blocked(db: &TestDb) -> Result<()> {
    timeout(WITHIN, async {
        loop {
            let waiting: bool = db
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                      WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0)",
                    &[],
                )
                .await?
                .get(0);
            if waiting {
                return Ok(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("nothing waits for the held lock")?
}

async fn count(db: &TestDb, table: &str) -> Result<i64> {
    Ok(db
        .client
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])
        .await?
        .get(0))
}

/// Fails unless `write` gives up in time with the timeout's own code.
async fn gives_up<T>(write: impl Future<Output = Result<T, DomainError>>) -> Result<()> {
    let result = timeout(WITHIN, write)
        .await
        .context("the write still waits for the lock")?;
    let error = result.err().context("the write went through a held lock")?;
    ensure!(
        error.class() == DomainErrorClass::Unavailable
            && error
                .detail()
                .is_some_and(|detail| detail["code"] == "cron_write_timeout"),
        "{error:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_held_job_row_ends_the_write() -> Result<()> {
    let (db, owner) = open().await?;
    let now = fixed_now();
    let job = job(&db, "held-row", false, now).await?;
    let holder = hold(&db, &job_row(job)).await?;

    gives_up(admit_manual(&db.pool, db.project, job, owner, now)).await?;
    assert_eq!(count(&db, "cron_runs").await?, 0);

    holder.batch_execute("ROLLBACK").await?;
    let admitted = admit_manual(&db.pool, db.project, job, owner, now).await?;
    assert!(matches!(admitted, ManualAdmission::Admitted(_)));
    Ok(())
}

#[tokio::test]
async fn a_held_admission_lock_ends_the_write() -> Result<()> {
    let (db, owner) = open().await?;
    let now = fixed_now();
    let job = job(&db, "held-admission", false, now).await?;
    let _holder = hold(&db, ADMISSION).await?;

    gives_up(admit_manual(&db.pool, db.project, job, owner, now)).await?;
    assert_eq!(count(&db, "cron_runs").await?, 0);
    Ok(())
}

/// The second wait does not get the whole time again.
#[tokio::test]
async fn two_waits_share_one_limit() -> Result<()> {
    let (db, owner) = open().await?;
    let now = fixed_now();
    let job = job(&db, "two-waits", false, now).await?;
    let _row = hold(&db, &job_row(job)).await?;
    let admission = hold(&db, ADMISSION).await?;

    let release = async {
        sleep(Duration::from_millis(1_800)).await;
        admission.batch_execute("ROLLBACK").await
    };
    // With 2 s for each wait the write would end after 3.8 s.
    let (ended, released) = tokio::join!(
        timeout(
            Duration::from_millis(3_500),
            gives_up(admit_manual(&db.pool, db.project, job, owner, now))
        ),
        release
    );
    released?;
    ended.context("the second wait got the whole time again")?
}

#[tokio::test]
async fn a_takeover_waits_no_longer_than_the_write() -> Result<()> {
    let (db, owner) = open().await?;
    let now = fixed_now();
    let job = job(&db, "takeover", false, now).await?;
    let _holder = hold(&db, &job_row(job)).await?;
    let successor = db.connect().await?;

    let takeover = async {
        blocked(&db).await?;
        timeout(
            TAKEOVER,
            successor.query_one(
                "SELECT pg_advisory_xact_lock($1)",
                &[&terminal_fence_key(TOKEN)],
            ),
        )
        .await
        .context("the takeover still waits for the write")??;
        anyhow::Ok(())
    };
    let (taken, _) = tokio::join!(
        takeover,
        timeout(WITHIN, admit_manual(&db.pool, db.project, job, owner, now))
    );
    taken
}

/// Not a check but a measurement: a job and its runs must go in one write, so this is the size
/// at which a deletion no longer fits the limit.
#[tokio::test]
#[ignore = "measures the deletion of a job with 50,000 runs"]
async fn deleting_a_job_with_a_long_history() -> Result<()> {
    let (db, owner) = open().await?;
    history(&db, owner, 50_000).await?;
    let job: Uuid = db
        .client
        .query_one("SELECT id FROM cron_jobs WHERE name = 'history'", &[])
        .await?
        .get(0);
    let root = tempfile::tempdir()?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
    let files = OutputFiles::hold(root.path())?;
    let started = Instant::now();
    let deleted = Jobs::delete(&db.pool, db.project, job, Some(&files)).await;
    println!("50,000 runs: {deleted:?} after {:?}", started.elapsed());
    println!("runs left: {}", count(&db, "cron_runs").await?);
    Ok(())
}

/// A removed system job that cannot be deleted in time is left for a later tick.
#[tokio::test]
async fn a_held_removed_job_does_not_stop_the_tick() -> Result<()> {
    let (db, owner) = open().await?;
    let now = fixed_now();
    let removed = job(&db, "gobby:dispatcher", true, now).await?;
    let due = job(&db, "due", false, now).await?;
    let mut scheduler = Scheduler::new(owner.machine_id, owner.scheduler_owner);
    scheduler.reconcile(&db.pool, now).await?;
    let holder = hold(&db, &job_row(removed)).await?;
    let config = SchedulerConfig::default();

    let claimed = timeout(WITHIN * 2, scheduler.tick(&db.pool, &config, now))
        .await
        .context("the tick still waits for the removed job")??;
    let claimed: Vec<_> = claimed.iter().map(|claim| claim.job.id.clone()).collect();
    assert_eq!(claimed, [due.to_string()]);
    assert_eq!(count(&db, "cron_jobs").await?, 2);

    holder.batch_execute("ROLLBACK").await?;
    scheduler.tick(&db.pool, &config, now).await?;
    assert_eq!(count(&db, "cron_jobs").await?, 1);
    Ok(())
}

/// `total` finished runs of one job, the first the oldest, and a log of each delete's size.
async fn history(db: &TestDb, owner: AdmissionOwner, total: i32) -> Result<()> {
    let now = fixed_now();
    let job = job(db, "history", false, now + TimeDelta::days(1)).await?;
    db.client
        .execute(
            "INSERT INTO cron_runs
               (id, cron_job_id, machine_id, status, scheduler_owner, triggered_at, created_at)
             SELECT gen_random_uuid(), $1, $2, 'completed', $3, at, at
               FROM generate_series(1, $5::int4) n,
                    LATERAL (SELECT $4::timestamptz + n * interval '1 second' AS at) t",
            &[
                &job,
                &owner.machine_id,
                &owner.scheduler_owner.to_string(),
                &(now - TimeDelta::days(30)),
                &total,
            ],
        )
        .await?;
    db.client
        .batch_execute(
            "CREATE TABLE deletes (n BIGSERIAL, size BIGINT);
             CREATE FUNCTION log_delete() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
             BEGIN
                 INSERT INTO deletes (size) SELECT count(*) FROM gone;
                 RETURN NULL;
             END $$;
             CREATE TRIGGER log_delete AFTER DELETE ON cron_runs
                 REFERENCING OLD TABLE AS gone FOR EACH STATEMENT EXECUTE FUNCTION log_delete();",
        )
        .await?;
    Ok(())
}

async fn deletes(db: &TestDb) -> Result<Vec<i64>> {
    Ok(db
        .client
        .query("SELECT size FROM deletes WHERE size > 0 ORDER BY n", &[])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

#[tokio::test]
async fn cleanup_deletes_expired_runs_in_pages() -> Result<()> {
    for with_files in [false, true] {
        let (db, owner) = open().await?;
        history(&db, owner, 1_200).await?;
        let root = tempfile::tempdir()?;
        let mut scheduler = Scheduler::new(owner.machine_id, owner.scheduler_owner);
        if with_files {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
            scheduler.set_output_files(OutputFiles::hold(root.path())?);
            // A receipt of the first page that cannot be read holds back no later page.
            let oldest: Uuid = db
                .client
                .query_one("SELECT id FROM cron_runs ORDER BY created_at LIMIT 1", &[])
                .await?
                .get(0);
            let directory = root.path().join("cron").join(oldest.to_string());
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&directory)?;
            std::fs::write(directory.join("output.identity"), "not a receipt")?;
        }
        let now = fixed_now();
        scheduler.reconcile(&db.pool, now).await?;
        scheduler
            .cleanup(&db.pool, &SchedulerConfig::default(), 7, now)
            .await?;
        assert_eq!(deletes(&db).await?, [500, 500, 200], "files: {with_files}");
        assert_eq!(count(&db, "cron_runs").await?, 0);
    }
    Ok(())
}

#[tokio::test]
async fn a_lease_lost_between_pages_ends_the_cleanup() -> Result<()> {
    let (db, owner) = open().await?;
    history(&db, owner, 1_200).await?;
    let mut scheduler = Scheduler::new(owner.machine_id, owner.scheduler_owner);
    let now = fixed_now();
    scheduler.reconcile(&db.pool, now).await?;
    db.client
        .batch_execute(&format!(
            "CREATE FUNCTION rotate_epoch() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
             BEGIN
                 UPDATE deployment_runtime SET fencing_epoch = 2
                  WHERE deployment_token = '{TOKEN}';
                 RETURN NULL;
             END $$;
             CREATE TRIGGER rotate_epoch AFTER INSERT ON deletes
                 FOR EACH STATEMENT EXECUTE FUNCTION rotate_epoch();"
        ))
        .await?;
    let ended = scheduler
        .cleanup(&db.pool, &SchedulerConfig::default(), 7, now)
        .await;
    assert_eq!(count(&db, "cron_runs").await?, 700);
    let error = ended.expect_err("the second page has no lease");
    assert_eq!(
        error.detail().context("refusal detail")?["code"],
        "stale_epoch"
    );
    Ok(())
}

#[tokio::test]
async fn a_stop_between_pages_ends_the_cleanup() -> Result<()> {
    let (db, owner) = open().await?;
    history(&db, owner, 1_200).await?;
    let mut scheduler = Scheduler::new(owner.machine_id, owner.scheduler_owner);
    let now = fixed_now();
    scheduler.reconcile(&db.pool, now).await?;
    let stop = scheduler.stop_signal();
    let holder = hold(
        &db,
        "SELECT 1 FROM cron_runs WHERE id =
             (SELECT id FROM cron_runs ORDER BY created_at OFFSET 700 LIMIT 1) FOR UPDATE",
    )
    .await?;
    let config = SchedulerConfig::default();
    let stopping = async {
        blocked(&db).await?;
        stop.request();
        holder.batch_execute("ROLLBACK").await?;
        anyhow::Ok(())
    };
    let (ended, stopped) = tokio::join!(scheduler.cleanup(&db.pool, &config, 7, now), stopping);
    stopped?;
    ended?;
    // The page that was open when the stop came is finished; the next one is not started.
    assert_eq!(count(&db, "cron_runs").await?, 200);
    Ok(())
}
