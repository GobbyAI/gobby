use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use chrono::Utc;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::write_fence::WriteFence;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::model::RunStatus;
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RunOutcome, Scheduler, SchedulerConfig};
use uuid::Uuid;

use super::{CronBinding, CronLease, CronRuntime, tests::machine};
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
