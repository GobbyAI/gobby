#![allow(dead_code)]

mod support;

use anyhow::{Context, Result};
use chrono::TimeDelta;
use gobby_cron::admission::{AdmissionOwner, ManualAdmission, admit_manual};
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
    let mut db = fixture.connect().await?;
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
    scheduler.reconcile(&mut db, now).await?;
    let claimed = scheduler.tick(&mut db, &config, now).await?;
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
    assert!(
        scheduler
            .finish(
                &mut db,
                interval_id,
                RunOutcome::Failed("fixture failure".into()),
                finished
            )
            .await?
    );
    assert!(
        scheduler
            .finish(&mut db, once_id, RunOutcome::Skipped, finished)
            .await?
    );
    let changed = stored_job(&fixture, interval).await?;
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
    let next = scheduler.tick(&mut db, &config, next_at).await?;
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].run.cron_job_id, interval.to_string());
    let next_id = Uuid::parse_str(&next[0].run.id)?;
    assert!(
        scheduler
            .finish(&mut db, next_id, RunOutcome::Completed, next_at)
            .await?
    );
    let completed = stored_job(&fixture, interval).await?;
    assert_eq!(completed.last_status.as_deref(), Some("completed"));
    assert_eq!(completed.consecutive_failures, 0);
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
    let mut db = fixture.connect().await?;
    let mut scheduler = Scheduler::new(local, owner);
    scheduler.reconcile(&mut db, now).await?;

    let orphan_job = job(&fixture, "owner-orphan").await?;
    let stale_job = job(&fixture, "stale-local").await?;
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
    let far = active(&db, foreign_job, foreign, owner).await?;
    let other = active(&db, other_job, local, other_owner).await?;
    let finished = active(&db, finished_job, local, owner).await?;
    let session = parent(&fixture, finished_job, finished, local, "shell").await?;
    let config = SchedulerConfig::default();
    let stale_at = now - TimeDelta::seconds(config.stale_run_timeout_seconds + 1);
    db.execute(
        "UPDATE cron_runs SET started_at = $1 WHERE id = ANY($2)",
        &[&stale_at, &vec![stale, far]],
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

    assert!(scheduler.tick(&mut db, &config, now).await?.is_empty());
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
    assert_eq!(
        stored_run(&fixture, other).await?.status,
        RunStatus::Running
    );
    let state: String = db
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
        .await?
        .get(0);
    assert_eq!(state, "deleted");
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
    let mut db = fixture.connect().await?;
    let now = fixed_now();
    scheduler.reconcile(&mut db, now).await?;
    let id = job(&fixture, "manual-after-orphan").await?;
    let orphan = active(&db, id, local, owner).await?;
    let config = SchedulerConfig {
        max_concurrent_jobs: 1,
        ..SchedulerConfig::default()
    };
    let result = scheduler
        .manual(&mut db, fixture.project, id, &config, now)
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
    let mut db = fixture.connect().await?;
    let config = SchedulerConfig::default();
    let now = fixed_now();

    assert_eq!(
        scheduler
            .tick(&mut db, &config, now)
            .await
            .unwrap_err()
            .message(),
        RECONCILIATION_PENDING
    );
    db.batch_execute("ALTER TABLE cron_runs RENAME TO hidden_cron_runs")
        .await?;
    assert!(scheduler.reconcile(&mut db, now).await.is_err());
    db.batch_execute("ALTER TABLE hidden_cron_runs RENAME TO cron_runs")
        .await?;
    assert_eq!(
        scheduler
            .manual(&mut db, fixture.project, id, &config, now)
            .await
            .unwrap_err()
            .message(),
        RECONCILIATION_PENDING
    );
    let disabled = SchedulerConfig {
        enabled: false,
        ..config
    };
    scheduler.reconcile(&mut db, now).await?;
    assert!(scheduler.tick(&mut db, &disabled, now).await?.is_empty());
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
    let mut db = fixture.connect().await?;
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
    let report = scheduler.reconcile(&mut db, now).await?;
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
    let mut db = fixture.connect().await?;
    let now = fixed_now();
    let owner = Uuid::new_v4();
    let mut scheduler = Scheduler::new(local, owner);
    scheduler.reconcile(&mut db, now).await?;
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
            .reconcile(&mut db, now)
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
        admit_manual(&mut db, fixture.project, id, contender, now).await?,
        ManualAdmission::Active
    ));
    allow_reap.send(()).expect("worker is still draining");
    stop.await;
    reaped
        .try_recv()
        .context("worker must already be gone when stop returns")?;
    assert_eq!(stored_run(&fixture, run).await?.status, RunStatus::Running);
    let report = successor.reconcile(&mut db, now).await?;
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
    let mut db = fixture.connect().await?;
    let now = fixed_now();
    let owner = Uuid::new_v4();
    let mut old = Scheduler::new(machine, owner);
    old.reconcile(&mut db, now).await?;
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
    assert_eq!(successor.reconcile(&mut db, now).await?.dispatched, 1);
    successor.stop().await;
    let normalized = stored_run(&fixture, run).await?;
    assert_eq!(normalized.status, RunStatus::Dispatched);
    let linked = normalized.child.context("durable child")?;
    assert_eq!(linked.id, child.to_string());
    assert_eq!(linked.status.as_deref(), Some("waiting_approval"));
    assert_eq!(stored_job(&fixture, id).await?.next_run_at, Some(now));
    Ok(())
}
