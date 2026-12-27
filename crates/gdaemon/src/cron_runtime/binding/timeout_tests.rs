//! What becomes of a finished run, and of a recovery, whose write cannot get its locks in time
//! or loses its connection at COMMIT.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{TimeDelta, Utc};
use gobby_core::family::LeaseState;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::executor::ActionResult;
use gobby_cron::model::{CronRun, RunStatus};
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RunOutcome, Scheduler, SchedulerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::{CronBinding, CronLease, CronRuntime, CronSettings, tests::machine};
use crate::cron_runtime::test_support::{TestDb, seed_job};
use crate::lifecycle::worker_exchange::LEASE_LOSS_BOUND;

const TOKEN: &str = "cron-job-fence";
const ADMISSION: &str = "SELECT pg_advisory_xact_lock(hashtext('cron_run_admission'))";
/// Longer than one write may wait, so a holder this patient has made one give up.
const PAST_LIMIT: Duration = Duration::from_millis(3_500);

struct Fixture {
    db: TestDb,
    lease: Arc<CronLease>,
    job: Uuid,
    /// Lets the admitted run end.
    finish: Arc<Notify>,
    emitted: mpsc::UnboundedReceiver<Uuid>,
    /// What the daemon knows of its lease.
    authority: watch::Sender<LeaseState>,
}

async fn open_db() -> Result<TestDb> {
    TestDb::open().await?.context("requires isolated test hub")
}

impl Fixture {
    async fn open() -> Result<Self> {
        let db = open_db().await?;
        let pool = Arc::clone(&db.pool);
        Self::with_pool(db, pool).await
    }

    async fn with_pool(db: TestDb, pool: Arc<Pool>) -> Result<Self> {
        let machine = machine(&db).await?;
        let job = Uuid::new_v4();
        let later = Utc::now() + TimeDelta::days(1);
        seed_job(&db.client, job, db.project, "write-timeout", false, later).await?;
        let finish = Arc::new(Notify::new());
        let gate = Arc::clone(&finish);
        let (events, emitted) = mpsc::unbounded_channel();
        let (authority, state) = watch::channel(LeaseState::Active);
        let binding = CronBinding::new(
            pool,
            || {
                Ok(CronSettings {
                    scheduler: SchedulerConfig::default(),
                    running_timeout: Duration::from_secs(1_440),
                    shell_pipe_drain_grace: Duration::ZERO,
                    check_interval_seconds: 60,
                    cleanup_after_days: 7,
                })
            },
            move |_, _, _, _| {
                let gate = Arc::clone(&gate);
                async move {
                    gate.notified().await;
                    Some(RunOutcome::Action(ActionResult {
                        status: RunStatus::Completed,
                        output: Some("done".into()),
                        error: None,
                    }))
                }
            },
            move |run| {
                let _ = events.send(run);
                async {}
            },
        )
        .with_authority(state);
        let runtime = CronRuntime {
            scheduler: Scheduler::new(machine, Uuid::new_v4()),
        };
        let lease = CronLease::new(
            Arc::new(binding),
            runtime,
            false,
            &WriteFence::new(TOKEN, 1),
        )?;
        Ok(Self {
            db,
            lease,
            job,
            finish,
            emitted,
            authority,
        })
    }

    async fn admit(&self) -> Result<Uuid> {
        self.lease.recover().await?;
        let ManualAdmission::Admitted(claim) = self.lease.manual(self.db.project, self.job).await?
        else {
            anyhow::bail!("manual run was not admitted");
        };
        Ok(Uuid::parse_str(&claim.run.id)?)
    }

    /// Another session holding the locks `sql` takes until it is rolled back.
    async fn hold(&self, sql: &str) -> Result<tokio_postgres::Client> {
        let holder = self.db.connect().await?;
        holder.batch_execute(&format!("BEGIN; {sql}")).await?;
        Ok(holder)
    }

    async fn hold_job(&self) -> Result<tokio_postgres::Client> {
        let job = self.job;
        self.hold(&format!(
            "SELECT 1 FROM cron_jobs WHERE id = '{job}' FOR UPDATE"
        ))
        .await
    }

    async fn stored(&self, run: Uuid) -> Result<CronRun> {
        Runs::get(&self.db.client, self.db.project, run)
            .await?
            .context("admitted run")
    }

    async fn emits(&mut self) -> Result<Uuid> {
        timeout(LEASE_LOSS_BOUND, self.emitted.recv())
            .await
            .context("the finished run was never announced")?
            .context("the lease dropped its event channel")
    }
}

/// The run stays live between the tries, so the sweep of another step leaves it alone.
#[tokio::test]
async fn a_finished_run_outlasts_a_held_lock() -> Result<()> {
    let mut fixture = Fixture::open().await?;
    let run = fixture.admit().await?;
    let holder = fixture.hold_job().await?;
    let ended = Utc::now();
    fixture.finish.notify_one();
    sleep(PAST_LIMIT).await;

    let mut runtime = timeout(PAST_LIMIT * 3, fixture.lease.runtime.lock())
        .await
        .context("the finished run keeps every other scheduler step waiting")?;
    runtime
        .tick(&fixture.db.pool, &SchedulerConfig::default(), Utc::now())
        .await?;
    drop(runtime);
    assert_eq!(fixture.stored(run).await?.status, RunStatus::Pending);

    holder.batch_execute("ROLLBACK").await?;
    assert_eq!(fixture.emits().await?, run);
    let stored = fixture.stored(run).await?;
    assert_eq!(stored.status, RunStatus::Completed);
    assert_eq!(stored.output.as_deref(), Some("done"));
    let completed: chrono::DateTime<Utc> = fixture
        .db
        .client
        .query_one("SELECT completed_at FROM cron_runs WHERE id = $1", &[&run])
        .await?
        .get(0);
    ensure!(
        completed - ended < TimeDelta::from_std(PAST_LIMIT)?,
        "the run ended when its work did, not when its write went through"
    );
    fixture.lease.stop(LEASE_LOSS_BOUND).await;
    assert!(fixture.emitted.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn a_stop_ends_the_tries_of_a_finished_run() -> Result<()> {
    let mut fixture = Fixture::open().await?;
    let run = fixture.admit().await?;
    let holder = fixture.hold_job().await?;
    fixture.finish.notify_one();
    sleep(PAST_LIMIT).await;

    timeout(LEASE_LOSS_BOUND, fixture.lease.stop(LEASE_LOSS_BOUND * 2))
        .await
        .context("the finished run outlived the stop")?;
    holder.batch_execute("ROLLBACK").await?;
    sleep(PAST_LIMIT).await;
    assert_eq!(fixture.stored(run).await?.status, RunStatus::Pending);
    assert!(fixture.emitted.try_recv().is_err());
    Ok(())
}

/// A successor takes the scheduler while the finished run sleeps between two tries.
#[tokio::test]
async fn no_try_follows_a_successor() -> Result<()> {
    let mut fixture = Fixture::open().await?;
    let run = fixture.admit().await?;
    let holder = fixture.hold_job().await?;
    fixture.finish.notify_one();
    sleep(PAST_LIMIT).await;

    timeout(LEASE_LOSS_BOUND, async {
        while fixture.lease.runtime.try_lock().is_err() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("the finished run never lets go of the scheduler")?;
    let _successor = fixture.lease.successor(Uuid::new_v4())?;
    holder.batch_execute("ROLLBACK").await?;
    sleep(PAST_LIMIT).await;
    assert_eq!(fixture.stored(run).await?.status, RunStatus::Pending);
    assert!(fixture.emitted.try_recv().is_err());
    Ok(())
}

/// The daemon learns between two tries that its lease is gone. The database would still accept
/// the write, so the check before each try and the stop from `track` keep the run open for
/// recovery.
#[tokio::test]
async fn no_try_follows_an_inactive_lease() -> Result<()> {
    let mut fixture = Fixture::open().await?;
    let run = fixture.admit().await?;
    let holder = fixture.hold_job().await?;
    fixture.finish.notify_one();
    sleep(PAST_LIMIT).await;

    let between_tries = timeout(PAST_LIMIT * 3, fixture.lease.runtime.lock())
        .await
        .context("the finished run never lets go of the scheduler")?;
    fixture.authority.send_replace(LeaseState::Lost);
    holder.batch_execute("ROLLBACK").await?;
    drop(between_tries);
    sleep(PAST_LIMIT).await;
    assert_eq!(fixture.stored(run).await?.status, RunStatus::Pending);
    assert!(fixture.emitted.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn a_lost_lease_ends_the_tries_and_leaves_the_run_to_the_next_owner() -> Result<()> {
    let mut fixture = Fixture::open().await?;
    let run = fixture.admit().await?;
    let holder = fixture.hold_job().await?;
    fixture.finish.notify_one();
    sleep(Duration::from_millis(500)).await;
    fixture
        .db
        .client
        .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
        .await?;
    sleep(PAST_LIMIT).await;
    drop(
        timeout(PAST_LIMIT, fixture.lease.runtime.lock())
            .await
            .context("the lost lease still waits for the lock")?,
    );
    holder.batch_execute("ROLLBACK").await?;
    sleep(PAST_LIMIT).await;
    assert_eq!(fixture.stored(run).await?.status, RunStatus::Pending);
    assert!(fixture.emitted.try_recv().is_err());

    fixture.lease.stop(LEASE_LOSS_BOUND).await;
    let next = WriteFence::new(TOKEN, 2);
    fixture.db.pool.rebind_fence(next.clone());
    let successor = CronLease::new(
        Arc::clone(&fixture.lease.binding),
        fixture.lease.successor(Uuid::new_v4())?,
        false,
        &next,
    )?;
    assert_eq!(successor.recover().await?.interrupted, 1);
    assert_eq!(fixture.stored(run).await?.status, RunStatus::Interrupted);
    Ok(())
}

#[tokio::test]
async fn recovery_outlasts_a_held_lock() -> Result<()> {
    let fixture = Fixture::open().await?;
    let holder = fixture.hold(ADMISSION).await?;
    let release = async {
        sleep(PAST_LIMIT).await;
        holder.batch_execute("ROLLBACK").await
    };
    let (recovered, released) = tokio::join!(fixture.lease.recover(), release);
    released?;
    recovered?;
    let mut runtime = fixture.lease.runtime.lock().await;
    runtime
        .tick(&fixture.db.pool, &SchedulerConfig::default(), Utc::now())
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_stop_ends_the_tries_of_a_recovery() -> Result<()> {
    let fixture = Fixture::open().await?;
    let _holder = fixture.hold(ADMISSION).await?;
    let stop = async {
        sleep(Duration::from_millis(500)).await;
        fixture.lease.stop.request();
    };
    let (recovered, ()) = tokio::join!(timeout(LEASE_LOSS_BOUND, fixture.lease.recover()), stop);
    ensure!(
        recovered
            .context("the recovery outlived the stop")?
            .is_err(),
        "a stopped recovery reports no success"
    );
    Ok(())
}

/// Daemon readiness waits behind the recovery, so its tries have an end.
#[tokio::test]
async fn a_recovery_gives_up_in_the_end() -> Result<()> {
    let fixture = Fixture::open().await?;
    let holder = fixture.hold(ADMISSION).await?;
    ensure!(
        timeout(LEASE_LOSS_BOUND * 3, fixture.lease.recover())
            .await
            .context("the recovery never gives up")?
            .is_err(),
        "a recovery that gave up reports no success"
    );
    holder.batch_execute("ROLLBACK").await?;
    fixture.lease.recover().await?;
    Ok(())
}

/// Where the connection breaks when the armed COMMIT passes.
#[derive(Clone, Copy, Debug)]
enum Cut {
    BeforeCommit,
    AfterCommit,
}

/// Forwards connections to `target`; the first COMMIT after `armed` is set loses its own.
async fn breaking_proxy(target: String, cut: Cut, armed: Arc<AtomicBool>) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let (target, armed) = (target.clone(), Arc::clone(&armed));
            tokio::spawn(async move { forward(client, target, cut, armed).await });
        }
    });
    Ok(address)
}

async fn forward(
    mut client: TcpStream,
    target: String,
    cut: Cut,
    armed: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let mut server = TcpStream::connect(target).await?;
    let (mut sent, mut answered) = (vec![0; 16_384], vec![0; 16_384]);
    loop {
        tokio::select! {
            read = client.read(&mut sent) => {
                let bytes = &sent[..read?];
                if bytes.is_empty() {
                    return Ok(());
                }
                if bytes.windows(7).any(|window| window == b"COMMIT\0")
                    && armed.swap(false, Ordering::SeqCst)
                {
                    if matches!(cut, Cut::AfterCommit) {
                        server.write_all(bytes).await?;
                        // The answer proves the commit; the client never sees it.
                        let _ = server.read(&mut answered).await?;
                    }
                    return Ok(());
                }
                server.write_all(bytes).await?;
            }
            read = server.read(&mut answered) => {
                let bytes = &answered[..read?];
                if bytes.is_empty() {
                    return Ok(());
                }
                client.write_all(bytes).await?;
            }
        }
    }
}

#[tokio::test]
async fn an_unknown_commit_finishes_and_announces_the_run_once() -> Result<()> {
    for cut in [Cut::BeforeCommit, Cut::AfterCommit] {
        let db = open_db().await?;
        let config: tokio_postgres::Config = db.url().parse()?;
        let tokio_postgres::config::Host::Tcp(host) = &config.get_hosts()[0] else {
            anyhow::bail!("the test hub listens on TCP");
        };
        let target = format!("{host}:{}", config.get_ports()[0]);
        let armed = Arc::new(AtomicBool::new(false));
        let proxy = breaking_proxy(target.clone(), cut, Arc::clone(&armed)).await?;
        ensure!(
            db.url().contains(&target),
            "the hub URL names its host and port"
        );
        let pool = Pool::build(
            &db.url().replace(&target, &proxy),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-cron-commit".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(TOKEN, 1));
        let mut fixture = Fixture::with_pool(db, Arc::new(pool)).await?;
        let run = fixture.admit().await?;
        armed.store(true, Ordering::SeqCst);
        fixture.finish.notify_one();

        assert_eq!(
            fixture.emits().await.with_context(|| format!("{cut:?}"))?,
            run
        );
        ensure!(!armed.load(Ordering::SeqCst), "no COMMIT was cut");
        let stored = fixture.stored(run).await?;
        assert_eq!(stored.status, RunStatus::Completed);
        assert_eq!(stored.output.as_deref(), Some("done"));
        fixture.lease.stop(LEASE_LOSS_BOUND).await;
        assert!(fixture.emitted.try_recv().is_err(), "{cut:?}");
    }
    Ok(())
}
