//! What a scheduler may still change once its lease is gone. No row here sets the stop signal
//! before the refusal it checks, except the one about the stop signal itself.
#![allow(dead_code)]

mod support;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::write_fence::WriteFence;
use gobby_cron::admission::{AdmissionOwner, ManualAdmission, admit_manual, admit_scheduled};
use gobby_cron::jobs::Jobs;
use gobby_cron::model::{CronJob, RunStatus};
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RECONCILIATION_PENDING, RunOutcome, Scheduler, SchedulerConfig};
use serde_json::Value;
use support::{TestDb, fixed_now, seed_job};
use uuid::Uuid;

const TOKEN: &str = "cron-job-fence";

async fn open() -> Result<(TestDb, Uuid)> {
    let db = TestDb::open()
        .await?
        .context("requires isolated test hub")?;
    let [user, machine] = [Uuid::new_v4(), Uuid::new_v4()];
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'scheduler-fence@example.invalid', 'Cron fixture', 'fixture')",
            &[&user],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    Ok((db, machine))
}

async fn job(db: &TestDb, name: &str, due: DateTime<Utc>) -> Result<Uuid> {
    let id = Uuid::new_v4();
    seed_job(&db.client, id, db.project, name, false, due).await?;
    Ok(id)
}

async fn run(
    db: &TestDb,
    job: Uuid,
    machine: Uuid,
    owner: Uuid,
    status: &str,
    created: DateTime<Utc>,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO cron_runs
               (id, cron_job_id, machine_id, status, scheduler_owner, triggered_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $6)",
            &[&id, &job, &machine, &status, &owner.to_string(), &created],
        )
        .await?;
    Ok(id)
}

async fn stored_job(db: &TestDb, id: Uuid) -> Result<CronJob> {
    Jobs::get(&db.client, db.project, &id.to_string())
        .await?
        .context("seeded job")
}

async fn status(db: &TestDb, id: Uuid) -> Result<RunStatus> {
    Ok(Runs::get(&db.client, db.project, id)
        .await?
        .context("seeded run")?
        .status)
}

async fn snapshot(db: &TestDb) -> Result<Value> {
    Ok(db
        .client
        .query_one(
            "SELECT jsonb_build_object(
                 'jobs', (SELECT jsonb_agg(to_jsonb(j) ORDER BY id) FROM cron_jobs j),
                 'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM cron_runs r),
                 'sessions', (SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s)
             )",
            &[],
        )
        .await?
        .get(0))
}

/// Another daemon takes the lease; this process has not noticed yet.
async fn rotate(db: &TestDb) -> Result<()> {
    let changed = db
        .client
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&TOKEN],
        )
        .await?;
    ensure!(changed == 1, "the fixture holds one lease row");
    Ok(())
}

/// The lease is lost in the same commit as the first row `event` touches.
async fn rotate_on(db: &TestDb, event: &str, when: &str) -> Result<()> {
    db.client
        .batch_execute(&format!(
            "CREATE FUNCTION rotate_epoch() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 UPDATE deployment_runtime SET fencing_epoch = 2
                  WHERE deployment_token = '{TOKEN}';
                 RETURN NULL;
             END $$;
             CREATE TRIGGER rotate_epoch AFTER {event}
             FOR EACH ROW {when} EXECUTE FUNCTION rotate_epoch();"
        ))
        .await?;
    Ok(())
}

fn refused<T>(result: &Result<T, DomainError>) -> bool {
    matches!(result, Err(error) if error.class() == DomainErrorClass::Conflict
        && error.detail().is_some_and(|detail| detail["code"] == "stale_epoch"))
}

#[tokio::test]
async fn admission_refuses_a_newer_epoch() -> Result<()> {
    let (db, machine) = open().await?;
    let now = fixed_now();
    let owner = AdmissionOwner {
        machine_id: machine,
        scheduler_owner: Uuid::new_v4(),
        max_concurrent_jobs: 5,
    };
    let [due, asked] = [job(&db, "due", now).await?, job(&db, "asked", now).await?];
    let [late_due, late_asked] = [
        job(&db, "late-due", now).await?,
        job(&db, "late-asked", now).await?,
    ];
    let claimed = admit_scheduled(&db.pool, db.project, due, now, owner, now).await?;
    assert!(claimed.is_some(), "the current owner still claims");
    let admitted = admit_manual(&db.pool, db.project, asked, owner, now).await?;
    assert!(matches!(admitted, ManualAdmission::Admitted(_)));

    rotate(&db).await?;
    let before = snapshot(&db).await?;
    let claim = admit_scheduled(&db.pool, db.project, late_due, now, owner, now).await;
    assert!(refused(&claim), "{claim:?}");
    let manual = admit_manual(&db.pool, db.project, late_asked, owner, now).await;
    assert!(refused(&manual), "{manual:?}");
    assert_eq!(snapshot(&db).await?, before);
    db.close().await
}

#[tokio::test]
async fn a_lease_lost_at_the_first_closed_parent_ends_the_tick() -> Result<()> {
    let (db, machine) = open().await?;
    let now = fixed_now();
    let owner = Uuid::new_v4();
    let mut scheduler = Scheduler::new(machine, owner);
    scheduler.reconcile(&db.pool, now).await?;
    for name in ["one", "two"] {
        let job = job(&db, name, now + TimeDelta::days(1)).await?;
        let run = run(&db, job, machine, owner, "completed", now).await?;
        db.client
            .execute(
                "INSERT INTO sessions (id, external_id, source, machine_id, project_id, status)
                 VALUES ($1, $2, 'cron', $3, $4, 'active')",
                &[
                    &Uuid::new_v4(),
                    &format!("cron-{job}-{run}-{name}"),
                    &machine,
                    &db.project,
                ],
            )
            .await?;
    }
    let due = job(&db, "due", now).await?;
    let before = snapshot(&db).await?;
    rotate_on(
        &db,
        "UPDATE OF status ON sessions",
        "WHEN (NEW.status = 'deleted')",
    )
    .await?;

    let tick = scheduler
        .tick(&db.pool, &SchedulerConfig::default(), now)
        .await;
    assert!(refused(&tick), "{tick:?}");
    let states: Vec<String> = db
        .client
        .query("SELECT status FROM sessions ORDER BY status", &[])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(states, ["active", "deleted"]);
    let after = snapshot(&db).await?;
    assert_eq!(after["jobs"], before["jobs"], "job {due} is not claimed");
    assert_eq!(after["runs"], before["runs"]);
    db.close().await
}

#[tokio::test]
async fn a_claim_whose_lease_is_lost_is_settled_and_retried_once() -> Result<()> {
    let (db, machine) = open().await?;
    let now = fixed_now();
    let config = SchedulerConfig::default();
    let mut scheduler = Scheduler::new(machine, Uuid::new_v4());
    scheduler.reconcile(&db.pool, now).await?;
    let first = job(&db, "first", now - TimeDelta::seconds(1)).await?;
    let second = job(&db, "second", now).await?;
    let untouched = stored_job(&db, second).await?;
    rotate_on(&db, "INSERT ON cron_runs", "").await?;

    let tick = scheduler.tick(&db.pool, &config, now).await;
    assert!(refused(&tick), "no run is handed out: {tick:?}");
    let runs = db
        .client
        .query("SELECT id, cron_job_id FROM cron_runs", &[])
        .await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].get::<_, Uuid>(1), first);
    let lost: Uuid = runs[0].get(0);
    let kept = stored_job(&db, second).await?;
    assert_eq!(
        serde_json::to_value(kept)?,
        serde_json::to_value(untouched)?
    );

    scheduler.stop().await;
    db.pool.rebind_fence(WriteFence::new(TOKEN, 2));
    let mut successor = scheduler.successor(Uuid::new_v4());
    let report = successor.reconcile(&db.pool, now).await?;
    assert_eq!((report.interrupted, report.requeued), (1, 1));
    assert_eq!(status(&db, lost).await?, RunStatus::Interrupted);
    let retry = now + TimeDelta::seconds(60);
    assert_eq!(stored_job(&db, first).await?.next_run_at, Some(retry));
    let claims = successor.tick(&db.pool, &config, retry).await?;
    let retried = claims
        .iter()
        .filter(|claim| claim.job.id == first.to_string())
        .count();
    assert_eq!(retried, 1);
    let again = successor.tick(&db.pool, &config, retry).await?;
    assert!(again.is_empty(), "the retry is claimed once");
    successor.stop().await;
    db.close().await
}

#[tokio::test]
async fn a_run_from_before_a_regained_lease_cannot_finish() -> Result<()> {
    let (db, machine) = open().await?;
    let now = fixed_now();
    let job = job(&db, "lost-and-regained", now).await?;
    let mut scheduler = Scheduler::new(machine, Uuid::new_v4());
    scheduler.reconcile(&db.pool, now).await?;
    let claims = scheduler
        .tick(&db.pool, &SchedulerConfig::default(), now)
        .await?;
    let [claim] = claims.as_slice() else {
        anyhow::bail!("one due job gives one claim");
    };
    let run = Uuid::parse_str(&claim.run.id)?;
    rotate(&db).await?;
    db.pool.rebind_fence(WriteFence::new(TOKEN, 2));

    let before = snapshot(&db).await?;
    let finish = scheduler
        .finish(&db.pool, run, RunOutcome::Failed("late".into()), now)
        .await;
    assert!(refused(&finish), "{finish:?}");
    assert_eq!(
        snapshot(&db).await?,
        before,
        "failure count and next run stay"
    );

    scheduler.stop().await;
    let mut successor = scheduler.successor(Uuid::new_v4());
    assert_eq!(successor.reconcile(&db.pool, now).await?.interrupted, 1);
    assert_eq!(status(&db, run).await?, RunStatus::Interrupted);
    let settled = stored_job(&db, job).await?;
    assert_eq!(settled.next_run_at, Some(now + TimeDelta::seconds(60)));
    assert_eq!(settled.consecutive_failures, 0);
    db.close().await
}

#[tokio::test]
async fn a_stopped_lease_stays_stopped_when_its_epoch_is_armed_again() -> Result<()> {
    let (db, machine) = open().await?;
    let now = fixed_now();
    job(&db, "same-epoch", now).await?;
    let mut scheduler = Scheduler::new(machine, Uuid::new_v4());
    scheduler.reconcile(&db.pool, now).await?;
    let claims = scheduler
        .tick(&db.pool, &SchedulerConfig::default(), now)
        .await?;
    let [claim] = claims.as_slice() else {
        anyhow::bail!("one due job gives one claim");
    };
    let run = Uuid::parse_str(&claim.run.id)?;
    scheduler.stop().await;
    db.pool.revoke_fence();
    db.pool.rebind_fence(WriteFence::new(TOKEN, 1));

    let before = snapshot(&db).await?;
    let error = scheduler
        .finish(&db.pool, run, RunOutcome::Completed, now)
        .await
        .expect_err("the stop signal outlives the lease");
    assert_eq!(error.message(), RECONCILIATION_PENDING);
    assert_eq!(snapshot(&db).await?, before);
    let mut successor = scheduler.successor(Uuid::new_v4());
    assert_eq!(successor.reconcile(&db.pool, now).await?.interrupted, 1);
    assert_eq!(status(&db, run).await?, RunStatus::Interrupted);
    db.close().await
}

#[cfg(unix)]
mod output {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use gobby_cron::output_files::OutputFiles;

    use super::*;

    struct Stored {
        raw: PathBuf,
        before: Vec<(u64, Vec<u8>)>,
    }

    impl Stored {
        fn capture(root: &Path, files: &OutputFiles, run: Uuid) -> Result<Self> {
            let capture = files.capture(run, &b"kept output"[..])?;
            let raw = root.join(capture.facts.reference);
            let before = Self::read(&raw)?;
            Ok(Self { raw, before })
        }

        fn read(raw: &Path) -> Result<Vec<(u64, Vec<u8>)>> {
            [raw.to_owned(), raw.with_extension("identity")]
                .iter()
                .map(|path| Ok((std::fs::metadata(path)?.ino(), std::fs::read(path)?)))
                .collect()
        }

        fn unchanged(&self) -> bool {
            Self::read(&self.raw).is_ok_and(|now| now == self.before)
        }

        fn gone(&self) -> bool {
            !self.raw.exists() && !self.raw.with_extension("identity").exists()
        }
    }

    fn hold() -> Result<(tempfile::TempDir, OutputFiles)> {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let files = OutputFiles::hold(root.path())?;
        Ok((root, files))
    }

    #[tokio::test]
    async fn refused_deletions_keep_rows_and_output() -> Result<()> {
        let (db, machine) = open().await?;
        let (root, files) = hold()?;
        let now = fixed_now();
        let config = SchedulerConfig::default();
        let owner = Uuid::new_v4();
        let mut scheduler = Scheduler::new(machine, owner);
        scheduler.set_output_files(files.clone());
        scheduler.reconcile(&db.pool, now).await?;
        let later = now + TimeDelta::days(1);
        let kept = job(&db, "expired-history", later).await?;
        let removed = Uuid::new_v4();
        seed_job(
            &db.client,
            removed,
            db.project,
            "gobby:dispatcher",
            true,
            later,
        )
        .await?;
        let old = now - TimeDelta::days(2);
        let expired = run(&db, kept, machine, owner, "completed", old).await?;
        let of_removed = run(&db, removed, machine, owner, "completed", now).await?;
        let expired = Stored::capture(root.path(), &files, expired)?;
        let of_removed = Stored::capture(root.path(), &files, of_removed)?;

        rotate(&db).await?;
        let before = snapshot(&db).await?;
        let cleanup = scheduler.cleanup(&db.pool, &config, 1, now).await;
        assert!(refused(&cleanup), "{cleanup:?}");
        let tick = scheduler.tick(&db.pool, &config, now).await;
        assert!(refused(&tick), "{tick:?}");
        assert_eq!(snapshot(&db).await?, before);
        assert!(expired.unchanged() && of_removed.unchanged());

        scheduler.stop().await;
        db.pool.rebind_fence(WriteFence::new(TOKEN, 2));
        let mut successor = scheduler.successor(Uuid::new_v4());
        successor.reconcile(&db.pool, now).await?;
        successor.cleanup(&db.pool, &config, 1, now).await?;
        assert!(expired.gone(), "the current owner removes expired output");
        successor.tick(&db.pool, &config, now).await?;
        assert!(
            of_removed.gone(),
            "the current owner removes a removed job's output"
        );
        db.close().await
    }

    #[tokio::test]
    async fn orphaned_output_is_removed_only_under_the_lease() -> Result<()> {
        let mut escaped = Vec::new();
        for step in ["cleanup", "recovery"] {
            let (db, machine) = open().await?;
            let (root, files) = hold()?;
            let now = fixed_now();
            let owner = Uuid::new_v4();
            let mut scheduler = Scheduler::new(machine, owner);
            scheduler.set_output_files(files.clone());
            let job = job(&db, step, now + TimeDelta::days(1)).await?;
            // The step's own write commits and takes the lease away with it.
            let lost = if step == "cleanup" {
                scheduler.reconcile(&db.pool, now).await?;
                let old = now - TimeDelta::days(2);
                run(&db, job, machine, owner, "completed", old).await?;
                rotate_on(&db, "DELETE ON cron_runs", "").await?;
                let orphan = Stored::capture(root.path(), &files, Uuid::new_v4())?;
                let result = scheduler
                    .cleanup(&db.pool, &SchedulerConfig::default(), 1, now)
                    .await;
                (refused(&result), orphan)
            } else {
                run(&db, job, machine, owner, "running", now).await?;
                rotate_on(&db, "UPDATE OF status ON cron_runs", "").await?;
                let orphan = Stored::capture(root.path(), &files, Uuid::new_v4())?;
                let result = scheduler.reconcile(&db.pool, now).await;
                (refused(&result), orphan)
            };
            let epoch: i64 = db
                .client
                .query_one("SELECT fencing_epoch::bigint FROM deployment_runtime", &[])
                .await?
                .get(0);
            assert_eq!(epoch, 2, "{step} committed its own write first");
            let (was_refused, orphan) = lost;
            if !was_refused || !orphan.unchanged() {
                escaped.push((step, was_refused, orphan.unchanged()));
            } else {
                scheduler.stop().await;
                db.pool.rebind_fence(WriteFence::new(TOKEN, 2));
                let mut successor = scheduler.successor(Uuid::new_v4());
                successor.reconcile(&db.pool, now).await?;
                assert!(orphan.gone(), "the current owner removes the orphan");
            }
            db.close().await?;
        }
        assert!(
            escaped.is_empty(),
            "orphan retry without the lease (step, refused, kept): {escaped:?}"
        );
        Ok(())
    }
}
