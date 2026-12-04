use futures_util::future::BoxFuture;

use super::*;
use crate::admin_lifecycle::SHUTDOWN_PATH;
use crate::admin_lifecycle::ports::{HandoffGuard, HeldLease, PortUnavailable};
use crate::lease::{ActiveDaemonLease, LeaseMode, NamedLock};

#[derive(Clone)]
struct LeaseWitness {
    pool: Arc<Pool>,
    application: String,
    guard_release: Arc<Mutex<Option<(Instant, bool)>>>,
}

impl LeaseWitness {
    async fn held(&self) -> Result<bool> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
             WHERE a.datname = current_database() AND a.application_name = $1 \
             AND l.locktype = 'advisory' AND l.granted)",
                &[&self.application],
            )
            .await?;
        Ok(row.get(0))
    }
}

struct ObservedPort(PgHandoffGuard, LeaseWitness);

impl HandoffGuardPort for ObservedPort {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        let acquire = self.0.try_guard(machine_id);
        Box::pin(async move {
            Ok(HandoffGuard::new(Box::new(ObservedGuard(
                acquire.await?,
                self.1.clone(),
            ))))
        })
    }
}

struct ObservedGuard(HandoffGuard, LeaseWitness);

impl HeldLease for ObservedGuard {
    fn release(
        self: Box<Self>,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        Box::pin(async move {
            let held = self.1.held().await.map_err(|_| PortUnavailable)?;
            *self.1.guard_release.lock().unwrap() = Some((Instant::now(), held));
            self.0.release(deadline).await
        })
    }
}

async fn plain_stop_guard_order(fail_lease_release: bool) -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let guard_pool = pool(run.url(), APPLICATION)?;
    let probe = pool(run.url(), "gobby-gdaemon-guard-probe")?;
    let mut active = ActiveDaemonLease::new(
        probe.clone(),
        &MACHINE.to_string(),
        "guard-fixture",
        LeaseMode::Hub,
    )?;
    ensure!(
        active.try_acquire().await?,
        "fixture could not acquire daemon lease"
    );
    let witness = LeaseWitness {
        pool: probe.clone(),
        application: active.application_name().to_owned(),
        guard_release: Default::default(),
    };
    let active = Arc::new(NamedLock::new(active));
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        life,
        ..
    } = AdminRun::new(|ports| {
        ports.machine_id = MACHINE.to_string();
        ports.handoff = Arc::new(ObservedPort(
            PgHandoffGuard::new(guard_pool),
            witness.clone(),
        ));
    });
    supervisor.lease = Some(active.clone());
    supervisor.config.heartbeat_interval = Duration::from_secs(60);
    let status = supervisor.subscribe();
    let ops = supervisor.worker_ops();
    let lifetime = supervisor.run(life.shutdown.subscribe());
    let observer = async {
        let result = async {
            serving_generation(&life, home.path(), 1, &status, &admission, &ops, None)
                .await
                .map_err(|state| anyhow::anyhow!("generation 1 did not open {state}"))?;
            let reply = send(&door, SHUTDOWN_PATH).await;
            ensure!(
                reply.status() == axum::http::StatusCode::OK,
                "native guard must admit plain shutdown, got {}",
                reply.status()
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        // Held from the admitted stop on, before its teardown can reach the release, so the
        // release attempt waits on it (through T2 when kept) while the order is read.
        let scope_at = Instant::now();
        let hold = match result {
            Ok(()) => Some(
                active
                    .lock_as("guard fixture blocks daemon lease release")
                    .await,
            ),
            Err(_) => None,
        };
        let result = async {
            result?;
            ensure!(
                witness.held().await?,
                "lease must still be held during the stop's teardown"
            );
            ensure!(
                !staging_admitted(&probe).await?,
                "guard must still fence staging during the stop's teardown"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        // Keep the mutex held through the lifetime so its actual release attempt times out.
        let hold = hold.filter(|_| fail_lease_release);
        life.signal();
        (result, hold, scope_at)
    };
    let (exit, (observed, mut hold, scope_at)) = tokio::join!(lifetime, observer);
    observed?;
    // A release that times out is logged, and the stop goes on.
    assert_eq!(exit?, SupervisorExit::Stopped);
    let (released_at, lease_held) = witness
        .guard_release
        .lock()
        .unwrap()
        .expect("guard release must run after the actual daemon lease release attempt");
    assert_eq!(lease_held, fail_lease_release);
    if fail_lease_release {
        assert!(
            released_at >= scope_at + budget::T2_LEASE,
            "guard released before the lease release timed out"
        );
    }
    assert_eq!(python_stage(&run, MACHINE).await?, "staging admitted");
    if let Some(lease) = &mut hold {
        lease.release().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_releases_guard_after_actual_daemon_lease_release() -> Result<()> {
    plain_stop_guard_order(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_releases_guard_after_failed_daemon_lease_release() -> Result<()> {
    plain_stop_guard_order(true).await
}
