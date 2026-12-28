use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::recovery_step::RecoverySlot;
use gobby_core::route_family::RouteFamily;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::family::CRON;
use gobby_cron::scheduler::SchedulerConfig;
use serde_json::json;
use uuid::Uuid;

use super::{ADMIT_WAIT, NamedFamily, ambiguous_lend, claim, fixture_config, ready_ran};
use super::{boots, records, recovery_driver, supervise, wait_until};
use crate::cron_runtime::test_support as cron_fixture;
use crate::cron_runtime::{CronBinding, CronSettings};
use crate::lease::{ActiveDaemonLease, LeaseMode, NamedLock};
use crate::lifecycle::backend::BackendSupervisor;
use crate::lifecycle::ownership::{OwnerKey, OwnerRow};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::service_inventory::StartEntry;
use crate::lifecycle::worker_exchange::ExchangeError;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::startup::gate::tests::hub::{Hub, hub_case};

const HANDLER: &str = "probe-cron-handler";
static HANDLER_FAMILY: NamedFamily = NamedFamily("probe-cron-owner");

async fn acquire_cron_lease(db: &cron_fixture::TestDb) -> Result<ActiveDaemonLease> {
    let mut lease = ActiveDaemonLease::new(
        Arc::clone(&db.pool),
        &Uuid::new_v4().to_string(),
        "cron-job-fence",
        LeaseMode::Standalone,
    )?;
    anyhow::ensure!(
        lease.try_acquire().await?,
        "acquire the isolated cron lease"
    );
    db.pool.rebind_fence(
        lease
            .write_fence()
            .context("cron lease has no write fence")?,
    );
    Ok(lease)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synthetic_manual_owner_stays_exclusive_after_respawn() -> Result<()> {
    hub_case(async |hub| {
        assert!(
            manual_case(hub).await?,
            "the current worker admits and dispatches the run"
        );
        Ok(())
    })
    .await
}

async fn manual_case(hub: &Hub) -> Result<bool> {
    let db = cron_fixture::TestDb::open()
        .await?
        .context("the Cron rows require an isolated test database")?;
    let project = db.project;
    let machine = Uuid::new_v4();
    let user = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 's11-cron-probe@example.invalid', 'Fixture', 'fixture')",
            &[&user],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    let jobs = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    for job in jobs {
        cron_fixture::seed_job(
            &db.client,
            job,
            project,
            &job.to_string(),
            false,
            Utc::now(),
        )
        .await?;
        db.client
            .execute(
                "UPDATE cron_jobs SET action_type = 'handler', action_config = $2,
                 next_run_at = now() + interval '1 hour' WHERE id = $1",
                &[&job, &json!({"handler": HANDLER})],
            )
            .await?;
    }
    let pool = db.pool.clone();
    let (dispatch, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
    let binding = CronBinding::new(
        pool,
        || {
            Ok(CronSettings {
                scheduler: SchedulerConfig::default(),
                running_timeout: Duration::from_secs(60),
                shell_pipe_drain_grace: Duration::ZERO,
                check_interval_seconds: 1,
                cleanup_after_days: 7,
            })
        },
        move |claim, _, _, _| {
            let _ = dispatch.send(claim.job.id);
            async { None }
        },
        |_| async {},
    );

    let home = hub.home.path();
    let script = json!({"by_spawn": {
        "1": {"services.start.embedding_check": {"op_failed": "fixture failure"}},
        "2": {"park_create": true},
    }});
    let scheduler = OwnerRow {
        keys: &[
            OwnerKey::Recovery(RecoverySlot::CronScheduler),
            OwnerKey::PeriodicStep("check-due-jobs"),
            OwnerKey::PeriodicStep("run-history-cleanup"),
        ],
        family: RouteFamily::<()>::name(&CRON),
        cut: |_| true,
    };
    let handler = OwnerRow {
        keys: &[
            OwnerKey::CronHandler(HANDLER),
            OwnerKey::Start(StartEntry::ExpansionCleanup),
        ],
        family: HANDLER_FAMILY.0,
        cut: |_| true,
    };
    let activation = [
        ActivationEntry {
            family: &CRON,
            backend: RouteBackend::Native,
        },
        ActivationEntry {
            family: &HANDLER_FAMILY,
            backend: RouteBackend::Native,
        },
    ];
    let recovery = recovery_driver(Vec::new());
    let owner = OnceLock::from(Arc::downgrade(&recovery));
    let manual = RecoveryDriver::cron_manual_service(Arc::new(owner));
    let lease = acquire_cron_lease(&db).await?;
    let mut supervisor = BackendSupervisor::with_runner(
        Some(Arc::new(NamedLock::new(lease))),
        claim(home),
        fixture_config(home, &script),
        RunnerMode::Rust,
    )
    .with_recovery(recovery)
    .with_native_cron(machine, RouteBackend::Native, binding)
    .with_owner_table(
        &[scheduler, handler],
        &activation,
        &FamilyContext::unconfigured(),
    )?;
    let exchange = supervisor.exchange_watch();
    let backend_status = supervisor.subscribe();
    let attached = |generation| {
        exchange
            .borrow()
            .as_ref()
            .is_some_and(|worker| worker.generation() == generation)
    };
    let (first, parked, current, current_dispatch) = supervise(&mut supervisor, async {
        anyhow::ensure!(
            ready_ran(home, 1).await,
            "first worker never received recovery readiness: status={:?}, boots={:?}, trace={:?}",
            *backend_status.borrow(),
            boots(home),
            records(home),
        );
        anyhow::ensure!(
            wait_until(ADMIT_WAIT, || attached(1)).await,
            "first worker received recovery readiness but did not attach: status={:?}, attached={:?}, boots={:?}, trace={:?}",
            *backend_status.borrow(),
            exchange.borrow().as_ref().map(|worker| worker.generation()),
            boots(home),
            records(home),
        );
        let first = (manual.0)(project, jobs[0]).await;
        let client = exchange
            .borrow()
            .clone()
            .context("first worker is attached")?;
        let retired = client
            .try_request(ambiguous_lend())
            .expect("queue worker retirement");
        assert_eq!(
            tokio::time::timeout(ADMIT_WAIT, retired).await?.err(),
            Some(ExchangeError::Unknown)
        );

        assert!(wait_until(ADMIT_WAIT, || home.join("create-parked").exists()).await);
        let parked = (manual.0)(project, jobs[1]).await;
        std::fs::write(home.join("create-release"), "")?;
        assert!(ready_ran(home, 2).await && wait_until(ADMIT_WAIT, || attached(2)).await);
        let current = (manual.0)(project, jobs[2]).await;
        let current_dispatch = tokio::time::timeout(ADMIT_WAIT, async {
            let id = jobs[2].to_string();
            while let Some(job) = dispatched.recv().await {
                if job == id {
                    return true;
                }
            }
            false
        })
        .await?;
        Ok::<_, anyhow::Error>((first, parked, current, current_dispatch))
    })
    .await?;

    let trace = records(home);
    assert!(
        trace
            .iter()
            .any(|entry| entry["spawn"] == 1 && entry["name"] == "services.start.embedding_check")
    );
    assert!(
        !trace
            .iter()
            .any(|entry| entry["name"] == "services.start.expansion_cleanup")
    );
    assert!(matches!(parked, Err(ref error) if error.class() == DomainErrorClass::Unavailable));
    let runs = db
        .client
        .query_one(
            "SELECT count(*) FROM cron_runs WHERE cron_job_id = ANY($1)",
            &[&jobs[..2].to_vec()],
        )
        .await?
        .get::<_, i64>(0);
    assert!(
        matches!(first, Err(ref error) if error.class() == DomainErrorClass::Unavailable)
            && runs == 0,
        "a manual claim must wait for the handler cohort's startup omission: {first:?}, runs={runs}"
    );
    Ok(matches!(current, Ok(ManualAdmission::Admitted(_))) && current_dispatch)
}

#[path = "cron_ownership/due_direct.rs"]
mod due_direct;

#[path = "cron_ownership/lease_takeover.rs"]
mod lease_takeover;
