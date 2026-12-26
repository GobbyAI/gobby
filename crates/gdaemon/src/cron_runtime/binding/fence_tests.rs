use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::model::RunStatus;
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RunOutcome, Scheduler, SchedulerConfig};
use uuid::Uuid;

use super::{CronBinding, CronLease, CronRuntime, CronSettings, tests::machine};
use crate::cron_runtime::test_support::{TestDb, seed_job};

#[tokio::test]
async fn late_completion_cannot_adopt_rebound_pool_or_emit() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let machine = machine(&db).await?;
    let job = Uuid::new_v4();
    let now = Utc::now();
    seed_job(&db.client, job, db.project, "late-completion", false, now).await?;
    let emitted = Arc::new(AtomicUsize::new(0));
    let events = Arc::clone(&emitted);
    let binding = CronBinding::new(
        Arc::clone(&db.pool),
        || anyhow::bail!("the test supplies scheduler settings directly"),
        |_, _, _| async { None },
        move |_| {
            events.fetch_add(1, Ordering::Relaxed);
            async {}
        },
    );
    let runtime = CronRuntime {
        scheduler: Scheduler::new(machine, Uuid::new_v4()),
    };
    let lease = CronLease::new(
        Arc::new(binding),
        runtime,
        false,
        &WriteFence::new("cron-job-fence", 1),
    )?;
    lease.recover().await?;
    let ManualAdmission::Admitted(claim) = lease
        .runtime
        .lock()
        .await
        .manual(&db.pool, db.project, job, &SchedulerConfig::default(), now)
        .await?
    else {
        anyhow::bail!("manual run was not admitted");
    };
    let run = Uuid::parse_str(&claim.run.id)?;
    let prior = db.pool.capture_fence();
    db.client
        .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
        .await?;
    db.pool.rebind_fence(WriteFence::new("cron-job-fence", 2));
    let error = lease
        .complete(run, RunOutcome::Completed)
        .await
        .expect_err("the previous scheduler cannot finish under the new epoch");
    let domain = error.downcast_ref::<DomainError>().expect("typed refusal");
    assert_eq!(domain.class(), DomainErrorClass::Conflict);
    assert_eq!(
        domain.detail().expect("refusal detail")["code"],
        "stale_epoch"
    );
    assert_eq!(emitted.load(Ordering::Relaxed), 0);
    let stored = Runs::get(&db.client, db.project, run).await?.expect("run");
    assert_eq!(stored.status, RunStatus::Pending);
    assert!(stored.completed_at.is_none());
    let successor = lease.successor(Uuid::new_v4())?;
    let successor = CronLease::new(
        Arc::clone(&lease.binding),
        successor,
        false,
        &WriteFence::new("cron-job-fence", 2),
    )?;
    successor.recover().await?;
    let ManualAdmission::Admitted(claim) = successor
        .runtime
        .lock()
        .await
        .manual(&db.pool, db.project, job, &SchedulerConfig::default(), now)
        .await?
    else {
        anyhow::bail!("successor manual run was not admitted");
    };
    let current_run = Uuid::parse_str(&claim.run.id)?;
    let error = prior
        .scope(successor.complete(current_run, RunOutcome::Completed))
        .await
        .expect_err("a stale caller cannot borrow the successor's lease");
    let domain = error.downcast_ref::<DomainError>().expect("typed refusal");
    assert_eq!(domain.class(), DomainErrorClass::Conflict);
    assert_eq!(
        domain.detail().expect("refusal detail")["code"],
        "stale_epoch"
    );
    assert_eq!(emitted.load(Ordering::Relaxed), 0);
    assert!(
        successor
            .complete(current_run, RunOutcome::Completed)
            .await?
    );
    assert_eq!(emitted.load(Ordering::Relaxed), 1);
    Ok(())
}

/// A step that held a connection while it waited for the scheduler, or while its write opened,
/// would starve the others here until the checkout times out.
#[tokio::test]
async fn one_connection_serves_every_scheduler_step() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let machine = machine(&db).await?;
    let now = Utc::now();
    let [asked, due] = [Uuid::new_v4(), Uuid::new_v4()];
    seed_job(&db.client, asked, db.project, "asked", false, now).await?;
    seed_job(&db.client, due, db.project, "due", false, now).await?;
    db.client
        .execute(
            "UPDATE cron_jobs SET next_run_at = NULL WHERE id = $1",
            &[&asked],
        )
        .await?;
    let fence = WriteFence::new("cron-job-fence", 1);
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-cron-single".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(fence.clone());
    // A pool holds at least two connections, so the test keeps the other one.
    let _held = pool.get().await?;
    let settings = || CronSettings {
        scheduler: SchedulerConfig::default(),
        running_timeout: Duration::from_secs(1_440),
        check_interval_seconds: 60,
        cleanup_after_days: 7,
    };
    let (finished, mut completions) = tokio::sync::mpsc::unbounded_channel();
    let binding = CronBinding::new(
        Arc::new(pool),
        move || Ok(settings()),
        |_, _, _| async { Some(RunOutcome::Completed) },
        move |run| {
            let _ = finished.send(run);
            async {}
        },
    );
    let runtime = CronRuntime {
        scheduler: Scheduler::new(machine, Uuid::new_v4()),
    };
    let lease = CronLease::new(Arc::new(binding), runtime, false, &fence)?;
    lease.recover().await?;

    let current = settings();
    let (manual, tick, cleanup) = tokio::join!(
        lease.manual(db.project, asked),
        lease.tick(Arc::new(settings())),
        lease.cleanup(&current),
    );
    assert!(matches!(manual?, ManualAdmission::Admitted(_)));
    tick?;
    cleanup?;
    for _ in 0..2 {
        let run = tokio::time::timeout(Duration::from_secs(20), completions.recv())
            .await?
            .expect("a completion event");
        let stored = Runs::get(&db.client, db.project, run).await?.expect("run");
        assert_eq!(stored.status, RunStatus::Completed);
    }
    lease.stop(Duration::from_secs(5)).await;
    Ok(())
}
