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
        |_, _, _, _| async { None },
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

/// The epoch is unchanged when the run ends, so only the lost lease can refuse its result.
#[tokio::test]
async fn a_run_that_ends_after_the_loss_stays_open_until_the_next_lease_interrupts_it() -> Result<()>
{
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let machine = machine(&db).await?;
    let job = Uuid::new_v4();
    let now = Utc::now();
    seed_job(&db.client, job, db.project, "ends-after-loss", false, now).await?;
    let binding = CronBinding::new(
        Arc::clone(&db.pool),
        || anyhow::bail!("the test supplies scheduler settings directly"),
        |_, _, _, _| async { None },
        |_| async {},
    );
    let runtime = CronRuntime {
        scheduler: Scheduler::new(machine, Uuid::new_v4()),
    };
    let first = WriteFence::new("cron-job-fence", 1);
    db.pool.rebind_fence(first.clone());
    let lease = CronLease::new(Arc::new(binding), runtime, false, &first)?;
    lease.recover().await?;
    let run = admit(&lease, &db, job).await?;

    first.mark_lost();
    let late = lease.complete(run, RunOutcome::Completed).await;
    let open = Runs::get(&db.client, db.project, run).await?.expect("run");

    assert!(late.is_err(), "a lost lease recorded a result: {late:?}");
    assert_eq!(open.status, RunStatus::Pending);
    assert!(open.completed_at.is_none());

    db.client
        .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
        .await?;
    let second = WriteFence::new("cron-job-fence", 2);
    db.pool.rebind_fence(second.clone());
    let runtime = lease.successor(Uuid::new_v4())?;
    let successor = CronLease::new(Arc::clone(&lease.binding), runtime, false, &second)?;
    let report = successor.recover().await?;
    let interrupted = Runs::get(&db.client, db.project, run).await?.expect("run");
    let repeat = admit(&successor, &db, job).await?;
    let refused = lease.complete(repeat, RunOutcome::Completed).await?;
    let recorded = successor.complete(repeat, RunOutcome::Completed).await?;

    assert_eq!(report.interrupted, 1);
    assert_eq!(interrupted.status, RunStatus::Interrupted);
    assert!(!refused, "the lost lease finished the repeat");
    assert!(recorded, "the new lease records the repeat");
    Ok(())
}

async fn admit(lease: &CronLease, db: &TestDb, job: Uuid) -> Result<Uuid> {
    let mut runtime = lease.runtime.lock().await;
    let admission = runtime
        .manual(
            &db.pool,
            db.project,
            job,
            &SchedulerConfig::default(),
            Utc::now(),
        )
        .await?;
    let ManualAdmission::Admitted(claim) = admission else {
        anyhow::bail!("manual run was not admitted");
    };
    Ok(Uuid::parse_str(&claim.run.id)?)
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
        shell_pipe_drain_grace: Duration::ZERO,
        check_interval_seconds: 60,
        cleanup_after_days: 7,
    };
    let (finished, mut completions) = tokio::sync::mpsc::unbounded_channel();
    let binding = CronBinding::new(
        Arc::new(pool),
        move || Ok(settings()),
        |_, _, _, _| async { Some(RunOutcome::Completed) },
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
