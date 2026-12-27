#![allow(dead_code)]

mod support;

use anyhow::{Context, Result};
use chrono::TimeDelta;
use gobby_cron::admission::{AdmissionOwner, ManualAdmission, admit_manual};
use gobby_cron::executor::ActionResult;
use gobby_cron::jobs::Jobs;
use gobby_cron::model::{CronJob, CronRun, RunStatus};
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RECONCILIATION_PENDING, RunOutcome, Scheduler, SchedulerConfig};
use support::{TestDb, fixed_now, seed_job};
use tokio::sync::oneshot;
use tokio_postgres::Client;
use uuid::Uuid;

async fn machines(db: &Client) -> Result<[Uuid; 2]> {
    let user = Uuid::new_v4();
    let [local, foreign] = [Uuid::new_v4(), Uuid::new_v4()];
    db.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'scheduler@example.invalid', 'Cron scheduler', 'fixture')",
        &[&user],
    )
    .await?;
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
        &[&local, &foreign, &user],
    )
    .await?;
    Ok([local, foreign])
}

async fn job(fixture: &TestDb, name: &str) -> Result<Uuid> {
    let id = Uuid::new_v4();
    seed_job(
        &fixture.client,
        id,
        fixture.project,
        name,
        false,
        fixed_now(),
    )
    .await?;
    Ok(id)
}

async fn active(db: &Client, job: Uuid, machine: Uuid, owner: Uuid) -> Result<Uuid> {
    let run = Uuid::new_v4();
    db.execute(
        "INSERT INTO cron_runs (id, cron_job_id, machine_id, status, scheduler_owner, triggered_at)
         VALUES ($1, $2, $3, 'running', $4, $5)",
        &[&run, &job, &machine, &owner.to_string(), &fixed_now()],
    )
    .await?;
    Ok(run)
}

async fn stored_job(fixture: &TestDb, id: Uuid) -> Result<CronJob> {
    Jobs::get(&fixture.client, fixture.project, &id.to_string())
        .await?
        .context("seeded job")
}

#[tokio::test]
async fn later_admission_error_and_contention_preserve_earlier_claim() -> Result<()> {
    let db = TestDb::open()
        .await?
        .context("requires isolated test hub")?;
    let [local, foreign] = machines(&db.client).await?;
    let now = fixed_now();
    let mut scheduler = Scheduler::new(local, Uuid::new_v4());
    scheduler.reconcile(&db.pool, now).await?;
    let first = job(&db, "first").await?;
    let broken = job(&db, "statement-refused").await?;
    let contended = job(&db, "foreign-active").await?;
    db.client
        .execute(
            "UPDATE cron_jobs SET next_run_at = $2 WHERE id = $1",
            &[&first, &(now - TimeDelta::seconds(1))],
        )
        .await?;
    let foreign_run = active(&db.client, contended, foreign, Uuid::new_v4()).await?;
    db.client
        .batch_execute(&format!(
            "ALTER TABLE cron_runs ADD CHECK (cron_job_id <> '{broken}'::uuid)"
        ))
        .await?;
    let claims = scheduler
        .tick(&db.pool, &SchedulerConfig::default(), now)
        .await?;
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].job.id, first.to_string());
    let run = Uuid::parse_str(&claims[0].run.id)?;
    let (started, received) = oneshot::channel();
    assert!(scheduler.track(run, |_| async move {
        let _ = started.send(());
    }));
    tokio::time::timeout(std::time::Duration::from_secs(5), received).await??;
    assert_eq!(stored_run(&db, run).await?.status, RunStatus::Running);
    assert_eq!(
        stored_run(&db, foreign_run).await?.status,
        RunStatus::Running
    );
    assert_eq!(stored_job(&db, broken).await?.next_run_at, Some(now));
    assert_eq!(stored_job(&db, contended).await?.next_run_at, Some(now));
    db.close().await
}

async fn stored_run(fixture: &TestDb, id: Uuid) -> Result<CronRun> {
    Runs::get(&fixture.client, fixture.project, id)
        .await?
        .context("seeded run")
}

async fn parent(
    fixture: &TestDb,
    job: Uuid,
    run: Uuid,
    machine: Uuid,
    suffix: &str,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let external_id = format!("cron-{job}-{run}-{suffix}");
    fixture
        .client
        .execute(
            "INSERT INTO sessions (id, external_id, source, machine_id, project_id, status)
         VALUES ($1, $2, 'cron', $3, $4, 'active')",
            &[&id, &external_id, &machine, &fixture.project],
        )
        .await?;
    Ok(id)
}

#[tokio::test]
async fn ticks_and_bookkeeping_match_python() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [machine, _] = machines(&fixture.client).await?;
    let mut scheduler = Scheduler::new(machine, Uuid::new_v4());
    let config = SchedulerConfig::default();
    let now = fixed_now();
    let interval = job(&fixture, "tick-interval").await?;
    let once = job(&fixture, "tick-once").await?;
    let backed_off = job(&fixture, "tick-backoff").await?;
    fixture
        .client
        .execute(
            "UPDATE cron_jobs SET schedule_type = 'once', interval_seconds = NULL, run_at = $2,
             last_status = 'failed', last_run_at = $3, consecutive_failures = 2
         WHERE id = $1",
            &[&once, &now, &(now - TimeDelta::minutes(5))],
        )
        .await?;
    fixture.client.execute(
        "UPDATE cron_jobs SET last_status = 'failed', last_run_at = $2, consecutive_failures = 5
         WHERE id = $1", &[&backed_off, &now],
    ).await?;
    scheduler.reconcile(&fixture.pool, now).await?;
    let claimed = scheduler.tick(&fixture.pool, &config, now).await?;
    assert_eq!(claimed.len(), 2);
    let interval_run = claimed
        .iter()
        .find(|item| item.run.cron_job_id == interval.to_string())
        .context("interval claim")?;
    let once_run = claimed
        .iter()
        .find(|item| item.run.cron_job_id == once.to_string())
        .context("one-shot claim")?;
    let interval_id = Uuid::parse_str(&interval_run.run.id)?;
    let once_id = Uuid::parse_str(&once_run.run.id)?;
    assert!(!stored_job(&fixture, once).await?.enabled);
    assert_eq!(stored_job(&fixture, once).await?.next_run_at, None);
    assert_eq!(
        stored_job(&fixture, backed_off).await?.next_run_at,
        Some(now)
    );

    let finished = now + TimeDelta::seconds(1);
    let written = scheduler
        .finish(
            &fixture.pool,
            interval_id,
            RunOutcome::Failed("fixture\0failure".into()),
            finished,
        )
        .await;
    assert!(
        matches!(written, Ok(true)),
        "terminal write must succeed: {written:?}"
    );
    assert!(
        scheduler
            .finish(&fixture.pool, once_id, RunOutcome::Skipped, finished)
            .await?
    );
    let changed = stored_job(&fixture, interval).await?;
    let failed = stored_run(&fixture, interval_id).await?;
    assert_eq!(failed.error.as_deref(), Some("fixture\u{fffd}failure"));
    assert_eq!(failed.completed_at, Some(finished));
    assert_eq!(changed.last_run_at, Some(finished));
    assert_eq!(changed.last_status.as_deref(), Some("failed"));
    assert_eq!(changed.consecutive_failures, 1);
    assert_eq!(changed.next_run_at, Some(now + TimeDelta::seconds(90)));
    let skipped = stored_job(&fixture, once).await?;
    assert_eq!(skipped.last_run_at, Some(finished));
    assert_eq!(skipped.last_status.as_deref(), Some("skipped"));
    assert_eq!(skipped.consecutive_failures, 0);
    assert_eq!(
        stored_run(&fixture, once_id).await?.status,
        RunStatus::Skipped
    );

    let next_at = now + TimeDelta::seconds(90);
    let next = scheduler.tick(&fixture.pool, &config, next_at).await?;
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].run.cron_job_id, interval.to_string());
    let next_id = Uuid::parse_str(&next[0].run.id)?;
    assert!(
        scheduler
            .finish(
                &fixture.pool,
                next_id,
                RunOutcome::Action(ActionResult {
                    status: RunStatus::Completed,
                    output: Some("fixture\0output".into()),
                    error: None,
                }),
                next_at,
            )
            .await?
    );
    let completed_run = stored_run(&fixture, next_id).await?;
    assert_eq!(
        completed_run.output.as_deref(),
        Some("fixture\u{fffd}output")
    );
    assert_eq!(completed_run.completed_at, Some(next_at));
    let completed = stored_job(&fixture, interval).await?;
    assert_eq!(completed.last_status.as_deref(), Some("completed"));
    assert_eq!(completed.consecutive_failures, 0);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn retention_unlinks_after_commit_and_retries_owned_staging() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    use gobby_cron::output_files::OutputFiles;

    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [machine, _] = machines(&fixture.client).await?;
    let root = tempfile::tempdir()?;
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
    let files = OutputFiles::hold(root.path())?;
    let owner = Uuid::new_v4();
    let mut scheduler = Scheduler::new(machine, owner);
    scheduler.set_output_files(files.clone());
    let now = fixed_now();
    let config = SchedulerConfig::default();
    scheduler.reconcile(&fixture.pool, now).await?;
    let task = job(&fixture, "output-retention").await?;
    let retired = active(&fixture.client, task, machine, owner).await?;
    let live_task = job(&fixture, "live-output-retention").await?;
    let running = active(&fixture.client, live_task, machine, owner).await?;

    let capture = files.capture(retired, &b"terminal output"[..])?;
    let raw = root.path().join(capture.facts.reference);
    let receipt = raw.with_extension("identity");
    let capture = files.capture(running, &b"live output"[..])?;
    let live = root.path().join(capture.facts.reference);
    fixture
        .client
        .execute(
            "UPDATE cron_runs SET status = 'completed', created_at = $2 WHERE id = $1",
            &[&retired, &(now - TimeDelta::days(2))],
        )
        .await?;
    fixture
        .client
        .batch_execute(
            "CREATE FUNCTION refuse_cron_delete() RETURNS trigger LANGUAGE plpgsql AS
         'BEGIN RAISE EXCEPTION ''fixture rollback''; END';
         CREATE TRIGGER refuse_cron_delete BEFORE DELETE ON cron_runs
         FOR EACH ROW EXECUTE FUNCTION refuse_cron_delete()",
        )
        .await?;
    assert!(
        scheduler
            .cleanup(&fixture.pool, &config, 1, now)
            .await
            .is_err()
    );
    assert_eq!(
        stored_run(&fixture, retired).await?.status,
        RunStatus::Completed
    );
    assert_eq!(std::fs::read(&raw)?, b"terminal output");
    assert!(receipt.is_file());
    fixture
        .client
        .batch_execute("DROP TRIGGER refuse_cron_delete ON cron_runs")
        .await?;
    scheduler.cleanup(&fixture.pool, &config, 1, now).await?;
    assert!(!raw.exists());
    assert!(!receipt.exists());
    assert_eq!(std::fs::read(&live)?, b"live output");

    let orphan = Uuid::new_v4();
    let capture = files.capture(orphan, &b"complete stage before interrupted rename"[..])?;
    let raw = root.path().join(capture.facts.reference);
    let receipt = raw.with_extension("identity");
    let staged = raw.with_file_name(format!(".output.raw.{}.tmp", Uuid::new_v4().simple()));
    std::fs::rename(&raw, &staged)?;
    std::fs::write(&raw, b"substitute")?;
    let mut restarted = Scheduler::new(machine, Uuid::new_v4());
    restarted.set_output_files(files.clone());
    restarted.reconcile(&fixture.pool, now).await?;
    assert!(
        !staged.exists(),
        "orphaned staged inode must be removed by identity"
    );
    assert_eq!(std::fs::read(&raw)?, b"substitute");
    assert!(!receipt.exists());
    assert_eq!(std::fs::read(&live)?, b"live output");

    let stage_job = job(&fixture, "interrupted-receipted-stage").await?;
    let stage_id = active(&fixture.client, stage_job, machine, owner).await?;
    let unproven_job = job(&fixture, "interrupted-unreceipted-stage").await?;
    let unproven_id = active(&fixture.client, unproven_job, machine, owner).await?;
    fixture
        .client
        .execute(
            "UPDATE cron_runs SET started_at = $2, created_at = $2 WHERE id = ANY($1::uuid[])",
            &[&vec![stage_id, unproven_id], &now],
        )
        .await?;
    let capture = files.capture(stage_id, &b"receipted stage"[..])?;
    let raw = root.path().join(capture.facts.reference);
    let receipted = raw.with_file_name(format!(".output.raw.{}.tmp", Uuid::new_v4().simple()));
    std::fs::rename(&raw, &receipted)?;
    let directory = root.path().join("cron").join(unproven_id.to_string());
    std::fs::create_dir(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    let unreceipted = directory.join(format!(".output.raw.{}.tmp", Uuid::new_v4().simple()));
    std::fs::write(&unreceipted, b"ownership unproven")?;

    let mut restarted = Scheduler::new(machine, Uuid::new_v4());
    restarted.set_output_files(files);
    let report = restarted.reconcile(&fixture.pool, now).await?;
    assert_eq!(report.staged_captures.len(), 1);
    assert_eq!(report.staged_captures[0].run_id, stage_id);
    assert_eq!(report.staged_captures[0].identity, capture.facts.identity);
    let row = stored_run(&fixture, stage_id).await?;
    assert_eq!(row.status, RunStatus::Interrupted);
    assert_eq!(row.completed_at, Some(now));
    assert_eq!(
        row.error.as_deref(),
        Some("Cron run was interrupted by a daemon restart")
    );
    assert_eq!(row.output, None);
    assert!(!raw.exists());
    assert_eq!(std::fs::read(&receipted)?, b"receipted stage");
    let row = stored_run(&fixture, unproven_id).await?;
    assert_eq!(row.status, RunStatus::Interrupted);
    assert_eq!(row.completed_at, Some(now));
    assert_eq!(
        row.error.as_deref(),
        Some("Cron run was interrupted by a daemon restart. Cron shell output capture is unproven")
    );
    assert_eq!(row.output, None);
    assert_eq!(std::fs::read(&unreceipted)?, b"ownership unproven");
    scheduler
        .cleanup(&fixture.pool, &config, 1, now + TimeDelta::days(2))
        .await?;
    assert!(!receipted.exists());
    assert_eq!(std::fs::read(&unreceipted)?, b"ownership unproven");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn orphan_cleanup_continues_after_unlink_failure_and_first_page() -> Result<()> {
    use std::num::NonZeroUsize;
    use std::os::unix::fs::PermissionsExt;

    use gobby_core::files_home::{FilesHome, RelPath};
    use gobby_cron::output_files::OutputFiles;

    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [machine, _] = machines(&fixture.client).await?;
    let sandbox = tempfile::tempdir()?;
    let root = sandbox.path().join("files");
    std::fs::create_dir(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    let blocked = sandbox.path().join(".files.gobby-capture");
    std::fs::write(&blocked, b"prevents the held unlink capability")?;
    let old_files = OutputFiles::hold(&root)?;
    let owner = Uuid::new_v4();
    let mut scheduler = Scheduler::new(machine, owner);
    scheduler.set_output_files(old_files.clone());
    let now = fixed_now();
    let config = SchedulerConfig::default();
    scheduler.reconcile(&fixture.pool, now).await?;
    let cron = root.join("cron");
    std::fs::create_dir(&cron)?;
    std::fs::set_permissions(&cron, std::fs::Permissions::from_mode(0o700))?;
    for _ in 0..501 {
        let path = cron.join(Uuid::new_v4().to_string());
        std::fs::create_dir(&path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let home = FilesHome::hold(&root)?;
    let mut scan = home.scan_directory(&RelPath::new("cron")?)?;
    let page_size = NonZeroUsize::new(500).context("nonzero page size")?;
    let first = home.next_directory_page(&mut scan, page_size)?;
    assert_eq!(first.names.len(), 500);
    let later = home.next_directory_page(&mut scan, page_size)?;
    let name = later
        .names
        .first()
        .and_then(|name| name.to_str())
        .context("second-page UUID")?;
    let run = Uuid::parse_str(name)?;
    let task = job(&fixture, "failed-output-unlink").await?;
    fixture
        .client
        .execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, status, created_at, triggered_at)
         VALUES ($1, $2, $3, 'completed', $4, $4)",
            &[&run, &task, &machine, &(now - TimeDelta::days(2))],
        )
        .await?;
    let raw = root.join(
        old_files
            .capture(run, &b"retried output"[..])?
            .facts
            .reference,
    );
    scheduler.cleanup(&fixture.pool, &config, 1, now).await?;
    assert_eq!(std::fs::read(&raw)?, b"retried output");
    assert!(
        fixture
            .client
            .query_opt("SELECT id FROM cron_runs WHERE id = $1", &[&run])
            .await?
            .is_none(),
        "the row must commit before the failed unlink"
    );
    std::fs::remove_file(blocked)?;
    let mut restarted = Scheduler::new(machine, Uuid::new_v4());
    restarted.set_output_files(OutputFiles::hold(&root)?);
    restarted.reconcile(&fixture.pool, now).await?;
    assert!(raw.is_file(), "startup processes only the first page");
    restarted.cleanup(&fixture.pool, &config, 1, now).await?;
    assert!(!raw.exists(), "cleanup continues from the startup cursor");
    assert!(!raw.with_extension("identity").exists());
    Ok(())
}

#[tokio::test]
async fn each_tick_sweeps_without_a_due_job() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, foreign] = machines(&fixture.client).await?;
    let owner = Uuid::new_v4();
    let other_owner = Uuid::new_v4();
    let now = fixed_now();
    let db = fixture.connect().await?;
    let mut scheduler = Scheduler::new(local, owner);
    scheduler.reconcile(&fixture.pool, now).await?;

    let orphan_job = job(&fixture, "owner-orphan").await?;
    let stale_job = job(&fixture, "stale-local").await?;
    let tracked_job = job(&fixture, "tracked-local").await?;
    let foreign_job = job(&fixture, "foreign-owner").await?;
    let other_job = job(&fixture, "other-local-owner").await?;
    let finished_job = job(&fixture, "finished-parent").await?;
    let retired_prefix = job(&fixture, "gobby:codewiki-nightly:removed").await?;
    let removed = Uuid::new_v4();
    seed_job(
        &fixture.client,
        removed,
        fixture.project,
        "gobby:dispatcher",
        true,
        now,
    )
    .await?;
    let orphan = active(&db, orphan_job, local, owner).await?;
    let stale = active(&db, stale_job, local, other_owner).await?;
    let tracked = active(&db, tracked_job, local, owner).await?;
    assert!(scheduler.track(tracked, |mut stop| async move {
        let _ = stop.wait_for(|stopping| *stopping).await;
    }));
    let far = active(&db, foreign_job, foreign, owner).await?;
    let other = active(&db, other_job, local, other_owner).await?;
    let finished = active(&db, finished_job, local, owner).await?;
    let session = parent(&fixture, finished_job, finished, local, "shell").await?;
    let config = SchedulerConfig::default();
    let stale_at = now - TimeDelta::seconds(config.stale_run_timeout_seconds + 1);
    db.execute(
        "UPDATE cron_runs SET started_at = $1 WHERE id = ANY($2)",
        &[&stale_at, &vec![stale, far, tracked]],
    )
    .await?;
    db.execute(
        "UPDATE cron_runs SET status = 'completed' WHERE id = $1",
        &[&finished],
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET enabled = FALSE, next_run_at = NULL",
        &[],
    )
    .await?;

    assert!(
        scheduler
            .tick(&fixture.pool, &config, now)
            .await?
            .is_empty()
    );
    assert!(
        Jobs::get(&db, fixture.project, &removed.to_string())
            .await?
            .is_none()
    );
    assert!(
        Jobs::get(&db, fixture.project, &retired_prefix.to_string())
            .await?
            .is_some()
    );
    let survived = stored_run(&fixture, orphan).await?;
    assert_eq!(survived.status, RunStatus::Failed);
    assert_eq!(
        survived.error.as_deref(),
        Some("Orphaned cron run had no live scheduler task at dispatch time")
    );
    let stale = stored_run(&fixture, stale).await?;
    assert_eq!(stale.status, RunStatus::Failed);
    assert_eq!(
        stale.error.as_deref(),
        Some("Cron run exceeded running timeout (1560s)")
    );
    assert_eq!(stored_run(&fixture, far).await?.status, RunStatus::Running);
    let live = stored_run(&fixture, tracked).await?;
    assert_eq!(live.status, RunStatus::Running);
    assert!(live.error.is_none());
    assert_eq!(
        stored_run(&fixture, other).await?.status,
        RunStatus::Running
    );
    let state: String = db
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
        .await?
        .get(0);
    assert_eq!(state, "deleted");
    scheduler.stop().await;
    Ok(())
}

#[tokio::test]
async fn one_parent_that_cannot_close_does_not_hold_back_the_others() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, _] = machines(&fixture.client).await?;
    let owner = Uuid::new_v4();
    let now = fixed_now();
    let db = fixture.connect().await?;
    let mut scheduler = Scheduler::new(local, owner);
    scheduler.reconcile(&fixture.pool, now).await?;
    let mut parents = Vec::new();
    for name in ["first", "stuck", "last"] {
        let job = job(&fixture, name).await?;
        let run = active(&db, job, local, owner).await?;
        parents.push(parent(&fixture, job, run, local, name).await?);
    }
    db.batch_execute(
        "UPDATE cron_runs SET status = 'completed';
         UPDATE cron_jobs SET enabled = FALSE, next_run_at = NULL;
         CREATE FUNCTION refuse_stuck_close() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'synthetic refusal'; END $$;
         CREATE TRIGGER refuse_stuck_close AFTER UPDATE OF status ON sessions
         FOR EACH ROW WHEN (NEW.status = 'deleted' AND NEW.external_id LIKE '%-stuck')
         EXECUTE FUNCTION refuse_stuck_close();",
    )
    .await?;

    let tick = scheduler
        .tick(&fixture.pool, &SchedulerConfig::default(), now)
        .await;
    let mut states = Vec::new();
    for id in &parents {
        let row = db
            .query_one("SELECT status FROM sessions WHERE id = $1", &[id])
            .await?;
        states.push(row.get::<_, String>(0));
    }
    assert_eq!(states, ["deleted", "active", "deleted"]);
    assert!(tick.is_ok(), "one refused parent does not stop the tick");
    scheduler.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_parent_no_longer_finished_after_the_read_is_left_alone() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, _] = machines(&fixture.client).await?;
    let owner = Uuid::new_v4();
    let now = fixed_now();
    let db = fixture.connect().await?;
    let mut scheduler = Scheduler::new(local, owner);
    scheduler.reconcile(&fixture.pool, now).await?;

    // What happens to the other parent in the commit that closes the first.
    let on_run = |set: &str| {
        format!(
            "UPDATE cron_runs r SET {set} FROM sessions s JOIN agent_runs a
                 ON a.parent_session_id = s.id
             WHERE s.status = 'active'
               AND s.external_id = 'cron-' || r.cron_job_id || '-' || r.id || '-parent'"
        )
    };
    const LIVE_PIPELINE: &str = "has a live pipeline";
    let mut wrong = Vec::new();
    for (name, change, kept) in [
        ("runs again", on_run("status = 'running'"), "active"),
        ("has a live child", on_run("agent_run_id = a.id"), "active"),
        (
            LIVE_PIPELINE,
            "UPDATE pipeline_executions p SET status = 'running'
             FROM cron_runs r JOIN sessions s
                 ON s.external_id = 'cron-' || r.cron_job_id || '-' || r.id || '-parent'
             WHERE p.id = r.pipeline_execution_id AND s.status = 'active'"
                .to_owned(),
            "active",
        ),
        (
            "holds a spawn identity",
            on_run("status = 'failed', error = 'cron_spawn_identity_held:synthetic'"),
            "active",
        ),
        (
            "expired",
            "UPDATE sessions SET status = 'expired' WHERE source = 'cron' AND status = 'active'"
                .to_owned(),
            "expired",
        ),
    ] {
        db.batch_execute(
            "DROP TRIGGER IF EXISTS on_close ON sessions;
             DELETE FROM cron_runs; DELETE FROM agent_runs; DELETE FROM pipeline_executions;
             DELETE FROM sessions WHERE source = 'cron'",
        )
        .await?;
        for side in ["one", "two"] {
            let job = job(&fixture, &format!("{name} {side}")).await?;
            let run = active(&db, job, local, owner).await?;
            let session = parent(&fixture, job, run, local, "parent").await?;
            db.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
                 VALUES ($1, $2, $3, 'codex', 'running', 'fixture')",
                &[&Uuid::new_v4(), &local, &session],
            )
            .await?;
            if name == LIVE_PIPELINE {
                let execution = Uuid::new_v4();
                db.execute(
                    "INSERT INTO pipeline_executions (id, project_id, pipeline_name, status)
                     VALUES ($1, $2, 'synthetic-flow', 'completed')",
                    &[&execution, &fixture.project],
                )
                .await?;
                db.execute(
                    "UPDATE cron_runs SET pipeline_execution_id = $2 WHERE id = $1",
                    &[&run, &execution],
                )
                .await?;
            }
        }
        db.batch_execute(&format!(
            "UPDATE cron_runs SET status = 'completed';
             UPDATE cron_jobs SET enabled = FALSE, next_run_at = NULL;
             CREATE OR REPLACE FUNCTION on_close() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {change}; RETURN NULL; END $$;
             CREATE TRIGGER on_close AFTER UPDATE OF status ON sessions
             FOR EACH ROW WHEN (NEW.status = 'deleted') EXECUTE FUNCTION on_close();"
        ))
        .await?;
        let tick = scheduler
            .tick(&fixture.pool, &SchedulerConfig::default(), now)
            .await;
        let mut states: Vec<String> = db
            .query("SELECT status FROM sessions WHERE source = 'cron'", &[])
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        states.sort();
        let mut expected = ["deleted", kept];
        expected.sort_unstable();
        if states != expected || tick.is_err() {
            wrong.push((name, states, tick.err()));
        }
    }
    assert!(
        wrong.is_empty(),
        "closed though no longer finished: {wrong:#?}"
    );
    scheduler.stop().await;
    Ok(())
}

#[tokio::test]
async fn no_parent_is_closed_after_the_stop_signal() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, _] = machines(&fixture.client).await?;
    let owner = Uuid::new_v4();
    let now = fixed_now();
    let db = fixture.connect().await?;
    let mut scheduler = Scheduler::new(local, owner);
    scheduler.reconcile(&fixture.pool, now).await?;
    for name in ["one", "two", "three"] {
        let job = job(&fixture, name).await?;
        let run = active(&db, job, local, owner).await?;
        parent(&fixture, job, run, local, name).await?;
    }
    db.batch_execute(
        "UPDATE cron_runs SET status = 'completed';
         UPDATE cron_jobs SET enabled = FALSE, next_run_at = NULL",
    )
    .await?;

    // Every parent is held, so the tick is closing its first one when the stop arrives.
    let rival = fixture.connect().await?;
    rival
        .batch_execute("BEGIN; SELECT 1 FROM sessions FOR UPDATE")
        .await?;
    let stop = scheduler.stop_signal();
    let config = SchedulerConfig::default();
    let stopped = async {
        let blocker: i32 = rival
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        let held = loop {
            let held: bool = fixture
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&blocker],
                )
                .await?
                .get(0);
            if held || tokio::time::Instant::now() >= deadline {
                break held;
            }
            tokio::task::yield_now().await;
        };
        stop.request();
        rival.batch_execute("ROLLBACK").await?;
        anyhow::ensure!(held, "the tick never waited for a parent");
        Ok(())
    };
    let (tick, stopped) = tokio::join!(scheduler.tick(&fixture.pool, &config, now), stopped);
    stopped?;
    tick?;
    let closed: i64 = db
        .query_one(
            "SELECT count(*) FROM sessions WHERE source = 'cron' AND status = 'deleted'",
            &[],
        )
        .await?
        .get(0);
    assert_eq!(closed, 1, "only the parent it was closing");
    scheduler.stop().await;
    Ok(())
}

#[tokio::test]
async fn tick_holds_agent_identity_after_owned_dispatch_reply_loss() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [machine, _] = machines(&fixture.client).await?;
    let owner = Uuid::new_v4();
    let now = fixed_now();
    let db = fixture.connect().await?;
    let mut scheduler = Scheduler::new(machine, owner);
    scheduler.reconcile(&fixture.pool, now).await?;
    let job_id = job(&fixture, "agent-reply-loss").await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'agent_spawn', enabled = FALSE WHERE id = $1",
        &[&job_id],
    )
    .await?;
    let run_id = active(&db, job_id, machine, owner).await?;
    let session = parent(&fixture, job_id, run_id, machine, "agent-spawn").await?;
    let candidate = Uuid::new_v4();
    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
         VALUES ($1, $2, $3, 'codex', 'running', 'fixture')",
        &[&candidate, &machine, &session],
    )
    .await?;

    assert!(
        scheduler
            .tick(&fixture.pool, &SchedulerConfig::default(), now)
            .await?
            .is_empty()
    );
    let row = stored_run(&fixture, run_id).await?;
    assert_eq!(row.status, RunStatus::Failed);
    assert_eq!(
        row.error,
        Some(format!("cron_spawn_identity_held:no_terminal:{candidate}"))
    );
    let parent_status: String = db
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
        .await?
        .get(0);
    assert_eq!(parent_status, "active");
    db.execute(
        "UPDATE agent_runs SET status = 'success' WHERE id = $1",
        &[&candidate],
    )
    .await?;
    scheduler
        .tick(&fixture.pool, &SchedulerConfig::default(), now)
        .await?;
    let parent_status: String = db
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
        .await?
        .get(0);
    assert_eq!(parent_status, "deleted");
    Ok(())
}

#[tokio::test]
async fn manual_sweeps_before_admission() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, _] = machines(&fixture.client).await?;
    let owner = Uuid::new_v4();
    let mut scheduler = Scheduler::new(local, owner);
    let db = fixture.connect().await?;
    let now = fixed_now();
    scheduler.reconcile(&fixture.pool, now).await?;
    let id = job(&fixture, "manual-after-orphan").await?;
    let orphan = active(&db, id, local, owner).await?;
    let config = SchedulerConfig {
        max_concurrent_jobs: 1,
        ..SchedulerConfig::default()
    };
    let result = scheduler
        .manual(&fixture.pool, fixture.project, id, &config, now)
        .await?;
    assert!(matches!(result, ManualAdmission::Admitted(_)));
    assert_eq!(
        stored_run(&fixture, orphan).await?.status,
        RunStatus::Failed
    );
    assert_eq!(stored_job(&fixture, id).await?.next_run_at, Some(now));
    Ok(())
}

#[tokio::test]
async fn unreconciled_manual_and_scheduled_work_refuses_with_pending_code() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [machine, _] = machines(&fixture.client).await?;
    let mut scheduler = Scheduler::new(machine, Uuid::new_v4());
    let id = job(&fixture, "pending-reconciliation").await?;
    let db = fixture.connect().await?;
    let config = SchedulerConfig::default();
    let now = fixed_now();

    assert_eq!(
        scheduler
            .tick(&fixture.pool, &config, now)
            .await
            .unwrap_err()
            .message(),
        RECONCILIATION_PENDING
    );
    db.batch_execute("ALTER TABLE cron_runs RENAME TO hidden_cron_runs")
        .await?;
    assert!(scheduler.reconcile(&fixture.pool, now).await.is_err());
    db.batch_execute("ALTER TABLE hidden_cron_runs RENAME TO cron_runs")
        .await?;
    assert_eq!(
        scheduler
            .manual(&fixture.pool, fixture.project, id, &config, now)
            .await
            .unwrap_err()
            .message(),
        RECONCILIATION_PENDING
    );
    let disabled = SchedulerConfig {
        enabled: false,
        ..config
    };
    scheduler.reconcile(&fixture.pool, now).await?;
    assert!(
        scheduler
            .tick(&fixture.pool, &disabled, now)
            .await?
            .is_empty()
    );
    assert_eq!(stored_job(&fixture, id).await?.next_run_at, Some(now));
    assert!(
        Runs::list(&db, fixture.project, id, None, None)
            .await?
            .items
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn interrupted_recovery_requeues_without_bookkeeping_drift() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [machine, foreign] = machines(&fixture.client).await?;
    let old_owner = Uuid::new_v4();
    let db = fixture.connect().await?;
    let now = fixed_now();
    let future = now + TimeDelta::minutes(10);
    let sooner = now + TimeDelta::seconds(30);
    let ordinary = job(&fixture, "interrupted-local").await?;
    let parked = job(&fixture, "interrupted-parked").await?;
    let disabled = job(&fixture, "interrupted-disabled").await?;
    let near = job(&fixture, "interrupted-sooner").await?;
    let held = job(&fixture, "interrupted-held").await?;
    let remote = job(&fixture, "interrupted-foreign").await?;
    db.execute(
        "UPDATE cron_jobs SET next_run_at = $1, last_status = 'failed',
         last_run_at = $2, consecutive_failures = 3",
        &[&future, &now],
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET next_run_at = NULL, is_system = TRUE WHERE id = $1",
        &[&parked],
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET enabled = FALSE, schedule_type = 'once', run_at = $2 WHERE id = $1",
        &[&disabled, &now],
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET next_run_at = $2 WHERE id = $1",
        &[&near, &sooner],
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'agent_spawn' WHERE id = $1",
        &[&held],
    )
    .await?;
    let run = active(&db, ordinary, machine, old_owner).await?;
    let parked_run = active(&db, parked, machine, old_owner).await?;
    let disabled_run = active(&db, disabled, machine, old_owner).await?;
    let near_run = active(&db, near, machine, old_owner).await?;
    let held_run = active(&db, held, machine, old_owner).await?;
    let remote_run = active(&db, remote, foreign, old_owner).await?;
    let session = parent(&fixture, held, held_run, machine, "agent-spawn").await?;
    let candidate = Uuid::new_v4();
    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
         VALUES ($1, $2, $3, 'codex', 'running', 'fixture')",
        &[&candidate, &machine, &session],
    )
    .await?;
    db.execute(
        "UPDATE cron_runs SET completed_at = $2, error = 'existing' WHERE id = $1",
        &[&parked_run, &sooner],
    )
    .await?;

    let mut scheduler = Scheduler::new(machine, Uuid::new_v4());
    let report = scheduler.reconcile(&fixture.pool, now).await?;
    assert_eq!(report.interrupted, 4);
    assert_eq!(report.requeued, 1);
    for (job_id, next) in [
        (ordinary, Some(now + TimeDelta::seconds(60))),
        (parked, None),
        (disabled, Some(future)),
        (near, Some(sooner)),
        (held, Some(future)),
        (remote, Some(future)),
    ] {
        let row = stored_job(&fixture, job_id).await?;
        assert_eq!(row.next_run_at, next);
        assert_eq!(row.last_run_at, Some(now));
        assert_eq!(row.last_status.as_deref(), Some("failed"));
        assert_eq!(row.consecutive_failures, 3);
    }
    for id in [run, parked_run, disabled_run, near_run] {
        assert_eq!(
            stored_run(&fixture, id).await?.status,
            RunStatus::Interrupted
        );
    }
    let interrupted = stored_run(&fixture, run).await?;
    assert_eq!(interrupted.completed_at, Some(now));
    assert_eq!(
        interrupted.error.as_deref(),
        Some("Cron run was interrupted by a daemon restart")
    );
    let parked_run = stored_run(&fixture, parked_run).await?;
    assert_eq!(parked_run.completed_at, Some(sooner));
    assert_eq!(parked_run.error.as_deref(), Some("existing"));
    let held_run = stored_run(&fixture, held_run).await?;
    assert_eq!(held_run.status, RunStatus::Failed);
    assert_eq!(held_run.completed_at, Some(now));
    assert_eq!(
        held_run.error,
        Some(format!("cron_spawn_identity_held:no_terminal:{candidate}"))
    );
    assert_eq!(
        stored_run(&fixture, remote_run).await?.status,
        RunStatus::Running
    );
    Ok(())
}

#[tokio::test]
async fn lease_loss_never_releases_a_running_worker_op() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, remote] = machines(&fixture.client).await?;
    let db = fixture.connect().await?;
    let now = fixed_now();
    let owner = Uuid::new_v4();
    let mut scheduler = Scheduler::new(local, owner);
    scheduler.reconcile(&fixture.pool, now).await?;
    let id = job(&fixture, "old-worker-op").await?;
    let run = active(&db, id, local, owner).await?;
    let mut successor = scheduler.successor(Uuid::new_v4());
    let (saw_stop, stop_seen) = oneshot::channel();
    let (allow_reap, finish_reaping) = oneshot::channel();
    let (done, mut reaped) = oneshot::channel();
    assert!(scheduler.track(run, |mut stop| async move {
        stop.wait_for(|stopping| *stopping)
            .await
            .expect("lease stop signal");
        saw_stop.send(()).expect("stop observer");
        finish_reaping.await.expect("allow worker to reap");
        done.send(()).expect("lease stop observer");
    }));
    let stop = scheduler.stop();
    tokio::pin!(stop);
    tokio::select! {
        biased;
        () = &mut stop => panic!("lease stop returned before the worker drained"),
        result = stop_seen => result?,
    }
    assert_eq!(
        successor
            .reconcile(&fixture.pool, now)
            .await
            .unwrap_err()
            .message(),
        RECONCILIATION_PENDING
    );
    assert_eq!(stored_run(&fixture, run).await?.status, RunStatus::Running);
    let contender = AdmissionOwner {
        machine_id: remote,
        scheduler_owner: Uuid::new_v4(),
        max_concurrent_jobs: 1,
    };
    assert!(matches!(
        admit_manual(&fixture.pool, fixture.project, id, contender, now).await?,
        ManualAdmission::Active
    ));
    allow_reap.send(()).expect("worker is still draining");
    stop.await;
    reaped
        .try_recv()
        .context("worker must already be gone when stop returns")?;
    assert_eq!(stored_run(&fixture, run).await?.status, RunStatus::Running);
    let report = successor.reconcile(&fixture.pool, now).await?;
    assert_eq!(report.interrupted, 1);
    assert_eq!(
        stored_run(&fixture, run).await?.status,
        RunStatus::Interrupted
    );
    Ok(())
}

#[tokio::test]
async fn lease_loss_and_shutdown_preserve_durable_children() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [machine, _] = machines(&fixture.client).await?;
    let db = fixture.connect().await?;
    let now = fixed_now();
    let owner = Uuid::new_v4();
    let mut old = Scheduler::new(machine, owner);
    old.reconcile(&fixture.pool, now).await?;
    let id = job(&fixture, "durable-on-lease-loss").await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'pipeline' WHERE id = $1",
        &[&id],
    )
    .await?;
    let run = active(&db, id, machine, owner).await?;
    let child = Uuid::new_v4();
    db.execute(
        "INSERT INTO pipeline_executions (id, project_id, pipeline_name, status)
         VALUES ($1, $2, 'fixture-pipeline', 'waiting_approval')",
        &[&child, &fixture.project],
    )
    .await?;
    db.execute(
        "UPDATE cron_runs SET pipeline_execution_id = $2 WHERE id = $1",
        &[&run, &child],
    )
    .await?;
    old.stop().await;
    assert_eq!(stored_run(&fixture, run).await?.status, RunStatus::Running);
    let mut successor = Scheduler::new(machine, Uuid::new_v4());
    assert_eq!(successor.reconcile(&fixture.pool, now).await?.dispatched, 1);
    successor.stop().await;
    let normalized = stored_run(&fixture, run).await?;
    assert_eq!(normalized.status, RunStatus::Dispatched);
    let linked = normalized.child.context("durable child")?;
    assert_eq!(linked.id, child.to_string());
    assert_eq!(linked.status.as_deref(), Some("waiting_approval"));
    assert_eq!(stored_job(&fixture, id).await?.next_run_at, Some(now));
    Ok(())
}
