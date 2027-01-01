use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_core::family::LeaseState;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::model::{CronJob, RunStatus};
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RECONCILIATION_PENDING, Scheduler, SchedulerConfig};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use uuid::Uuid;

use crate::cron_runtime::test_support as cron_fixture;
use crate::lifecycle::worker_channel::{WorkerSpawn, attach, read_frame};
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, LEASE_LOSS_BOUND, Retire};
use crate::lifecycle::worker_handshake::{
    MAX_DOMAIN_OP_REQUEST_BYTES, WORKER_PROTOCOL_VERSION, WorkerSession,
};

use super::{CronBinding, CronLease, CronRuntime, CronSettings};

mod native_pipelines;

#[test]
fn workspace_backup_dispatch_requires_native_system_binding() -> Result<()> {
    let pool = Arc::new(gobby_core::postgres_pool::Pool::build(
        "host=localhost dbname=fixture",
        gobby_core::postgres_pool::PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-cron-inert-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let binding = CronBinding::new(
        pool,
        || Err(anyhow::anyhow!("test does not capture runtime settings")),
        |_, _, _, _| async { None },
        |_| async {},
    );
    let now = Utc::now();
    let mut job: CronJob = serde_json::from_value(json!({
        "id": Uuid::new_v4(),
        "project_id": Uuid::new_v4(),
        "name": "fixture-workspace-backup",
        "schedule_type": "cron",
        "action_type": "handler",
        "action_config": { "handler": "agent.workspaces" },
        "is_system": true,
        "created_at": now,
        "updated_at": now,
    }))?;

    assert_eq!(binding.workspace_maintenance_for(&job), None);
    let root = Path::new("/fixture/agents_workspaces");
    let active = binding.with_workspace_maintenance(root.to_path_buf());
    assert_eq!(active.workspace_maintenance_for(&job), Some(root));
    job.is_system = false;
    assert_eq!(active.workspace_maintenance_for(&job), None);
    job.is_system = true;
    job.action_config
        .insert("handler".to_owned(), json!("memory.dream"));
    assert_eq!(active.workspace_maintenance_for(&job), None);
    Ok(())
}

#[tokio::test]
async fn manual_dispatch_uses_one_recovered_lease_owner() -> Result<()> {
    let Some(fixture) = cron_fixture::TestDb::open().await? else {
        return Ok(());
    };
    let machine = machine(&fixture).await?;
    let project = fixture.project;
    let job = Uuid::new_v4();
    cron_fixture::seed_job(
        &fixture.client,
        job,
        project,
        "manual-lease",
        false,
        Utc::now(),
    )
    .await?;
    fixture.client.execute(
        "UPDATE cron_jobs SET action_config = action_config || '{\"restart_protected\": true}'::jsonb
          WHERE id = $1",
        &[&job],
    ).await?;
    let pool = Arc::clone(&fixture.pool);
    let (seen, mut dispatches) = mpsc::unbounded_channel();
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
        move |claim, _, mut stop, _| {
            let seen = seen.clone();
            async move {
                let _ = seen.send((claim.job.id, claim.run.id));
                let _ = stop.wait_for(|stopping| *stopping).await;
                None
            }
        },
        |_| async {},
    );
    let owner = Uuid::new_v4();
    let runtime = CronRuntime {
        scheduler: Scheduler::new(machine, owner),
    };
    let lease = CronLease::new(
        Arc::new(binding),
        runtime,
        false,
        &super::WriteFence::new("cron-job-fence", 1),
    )?;
    assert!(lease.protected_runs().await.is_err());
    let error = lease
        .manual(project, job)
        .await
        .expect_err("startup has not reconciled");
    assert_eq!(error.message(), RECONCILIATION_PENDING);
    lease.recover().await?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, job).await? else {
        anyhow::bail!("manual run did not admit after recovery");
    };
    assert_eq!(
        claim.run.scheduler_owner.as_deref(),
        Some(owner.to_string().as_str())
    );
    let protected = lease.protected_runs().await?;
    assert_eq!(protected.len(), 1);
    assert_eq!(protected[0].run_id.to_string(), claim.run.id);
    assert!(protected[0].remaining_seconds <= 1_440.0);
    assert_eq!(
        timeout(LEASE_LOSS_BOUND, dispatches.recv()).await?,
        Some((job.to_string(), claim.run.id))
    );
    assert!(matches!(
        lease.manual(project, job).await?,
        ManualAdmission::Active
    ));
    lease.stop(LEASE_LOSS_BOUND).await;
    assert!(lease.protected_runs().await.is_err());
    assert!(dispatches.try_recv().is_err());
    let count: i64 = fixture
        .client
        .query_one(
            "SELECT count(*) FROM cron_runs WHERE cron_job_id = $1",
            &[&job],
        )
        .await?
        .try_get(0)?;
    assert_eq!(count, 1);
    Ok(())
}

#[tokio::test]
async fn stopped_owner_refuses_due_and_manual_after_takeover() -> Result<()> {
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated hub required")?;
    let machine = machine(&fixture).await?;
    let job = Uuid::new_v4();
    cron_fixture::seed_job(
        &fixture.client,
        job,
        fixture.project,
        "stopped",
        false,
        Utc::now(),
    )
    .await?;
    let (old, settings) = native_lease(&fixture, machine, watch::channel(None).1).await?;
    old.stop(LEASE_LOSS_BOUND).await;
    let (successor, _) = native_lease(&fixture, machine, watch::channel(None).1).await?;
    assert!(old.tick(settings).await.is_err());
    assert!(old.manual(fixture.project, job).await.is_err());
    let count: i64 = fixture
        .client
        .query_one(
            "SELECT count(*) FROM cron_runs WHERE cron_job_id = $1",
            &[&job],
        )
        .await?
        .get(0);
    assert_eq!(count, 0);
    successor.stop(LEASE_LOSS_BOUND).await;
    Ok(())
}

#[tokio::test]
async fn scheduled_project_purge_runs_once_through_the_worker() -> Result<()> {
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated hub required")?;
    let machine = machine(&fixture).await?;
    let job = Uuid::new_v4();
    let project = fixture.project;
    let db = &fixture.client;
    cron_fixture::seed_job(db, job, project, "purge-due", false, Utc::now()).await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'handler', action_config = $2, is_system = true
         WHERE id = $1",
        &[&job, &json!({"handler": "projects:purge-expired"})],
    )
    .await?;
    let (retire, _retiring) = mpsc::unbounded_channel();
    let (driver, exchange, mut peer) = worker_link(1, retire)?;
    let (_publish, worker) = watch::channel(Some(exchange));
    let (lease, settings) = handler_lease(&fixture, machine, worker, None).await?;

    lease.tick(Arc::clone(&settings)).await?;
    let call = request(&mut peer, "cron.project_purge").await?;
    let claim = &call["body"]["params"]["claim"];
    let run_id: Uuid = serde_json::from_value(claim["run_id"].clone())?;
    assert_eq!(claim["project_id"], json!(project));
    assert_eq!(claim["machine_id"], json!(machine));
    reply(&mut peer, &call, Value::Null).await?;
    let poll = request(&mut peer, "cron.action_poll").await?;
    assert_eq!(&poll["body"]["params"]["claim"], claim);
    reply(
        &mut peer,
        &poll,
        json!({"status":"completed", "output":"purge finished"}),
    )
    .await?;
    let release = request(&mut peer, "cron.action_release").await?;
    assert_eq!(&release["body"]["params"]["claim"], claim);
    reply(&mut peer, &release, Value::Null).await?;

    let run = Runs::get(db, project, run_id).await?.context("purge run")?;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(run.output.as_deref(), Some("purge finished"));
    lease.tick(settings).await?;
    let count: i64 = db
        .query_one(
            "SELECT count(*) FROM cron_runs WHERE cron_job_id = $1",
            &[&job],
        )
        .await?
        .get(0);
    assert_eq!(count, 1);
    lease.stop(LEASE_LOSS_BOUND).await;
    driver.drain().await;
    Ok(())
}

#[tokio::test]
async fn registered_but_unowned_handler_reaches_only_python() -> Result<()> {
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated hub required")?;
    let machine = machine(&fixture).await?;
    let job = Uuid::new_v4();
    let project = fixture.project;
    let db = &fixture.client;
    cron_fixture::seed_job(db, job, project, "worker-only", false, Utc::now()).await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'handler', action_config = $2, is_system = true
         WHERE id = $1",
        &[&job, &json!({"handler": "agent.workspaces"})],
    )
    .await?;
    let (retire, _retiring) = mpsc::unbounded_channel();
    let (driver, exchange, mut peer) = worker_link(1, retire)?;
    let (_publish, worker) = watch::channel(Some(exchange));
    let mut handlers = crate::cron_runtime::NativeCronHandlers::default();
    handlers.register("agent.workspaces", |_, _, _| async {
        panic!("unowned handler ran natively")
    })?;
    let (lease, _) = handler_lease(&fixture, machine, worker, Some(Arc::new(handlers))).await?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, job).await? else {
        anyhow::bail!("expected worker claim");
    };
    let call = request(&mut peer, "cron.agent_workspaces").await?;
    assert_eq!(call["body"]["params"]["claim"]["run_id"], claim.run.id);
    reply(&mut peer, &call, Value::Null).await?;
    let poll = request(&mut peer, "cron.action_poll").await?;
    reply(
        &mut peer,
        &poll,
        json!({"status":"completed", "output":"worker-only"}),
    )
    .await?;
    let release = request(&mut peer, "cron.action_release").await?;
    reply(&mut peer, &release, Value::Null).await?;
    let id = claim.run.id.parse()?;
    let run = Runs::get(db, project, id).await?.context("worker run")?;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(run.output.as_deref(), Some("worker-only"));
    lease.stop(LEASE_LOSS_BOUND).await;
    driver.drain().await;
    Ok(())
}

#[tokio::test]
async fn a_user_prune_claim_records_skipped_when_the_bound_step_is_busy() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gobby_codeindex::jobs::prune;
    use gobby_cron::jobs::CODE_INDEX_PRUNE_HANDLER;

    use crate::periodic::natives::registered;
    use crate::periodic::{NativeFuture, NativeOutcome, NativeStep, NativeStop, Registry};

    struct BusyPrune(Arc<AtomicUsize>);
    impl NativeStep for BusyPrune {
        fn run(&self, _stop: NativeStop) -> NativeFuture {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: None,
                }
            })
        }
    }

    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated hub required")?;
    let machine = machine(&fixture).await?;
    let job = Uuid::new_v4();
    let project = fixture.project;
    let db = &fixture.client;
    cron_fixture::seed_job(db, job, project, "user-prune", false, Utc::now()).await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'handler', action_config = $2 WHERE id = $1",
        &[&job, &json!({"handler": CODE_INDEX_PRUNE_HANDLER})],
    )
    .await?;
    let (_worker, exchange) = watch::channel(None);
    let (finished, mut completions) = mpsc::unbounded_channel();
    let mut binding = worker_binding(&fixture, exchange);
    binding.emit = Box::new(move |run_id| {
        let finished = finished.clone();
        Box::pin(async move {
            let _ = finished.send(run_id);
        })
    });
    let (lease, _) = recovered_lease(machine, binding).await?;
    let registry = Registry::new(CronRuntime::group_specs(true));
    let spec = registered()
        .find(|entry| entry.step == prune::STEP)
        .and_then(|entry| entry.spec)
        .context("hourly prune group")?;
    let attempts = Arc::new(AtomicUsize::new(0));
    registry
        .bind_generation(
            spec(),
            prune::STEP,
            Arc::new(BusyPrune(Arc::clone(&attempts))),
        )
        .map_err(|error| anyhow::anyhow!("test prune binding: {error:?}"))?;
    lease.bind(&registry)?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, job).await? else {
        anyhow::bail!("expected a user prune claim");
    };
    let id = claim.run.id.parse()?;
    assert_eq!(
        timeout(LEASE_LOSS_BOUND, completions.recv()).await?,
        Some(id)
    );
    let run = Runs::get(db, project, id)
        .await?
        .context("user prune run")?;
    assert_eq!(run.status, RunStatus::Skipped);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    lease.stop(LEASE_LOSS_BOUND).await;
    Ok(())
}

#[tokio::test]
async fn unrecognized_handlers_cannot_reach_either_executor() -> Result<()> {
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated hub required")?;
    let machine = machine(&fixture).await?;
    let (retire, _retiring) = mpsc::unbounded_channel();
    let (driver, exchange, peer) = worker_link(1, retire)?;
    let (_publish, worker) = watch::channel(Some(exchange));
    let (lease, _) = native_lease(&fixture, machine, worker).await?;
    for handler in ["", "unknown-probe"] {
        let job = Uuid::new_v4();
        cron_fixture::seed_job(
            &fixture.client,
            job,
            fixture.project,
            &job.to_string(),
            false,
            Utc::now(),
        )
        .await?;
        fixture
            .client
            .execute(
                "UPDATE cron_jobs SET action_type = 'handler', action_config = $2 WHERE id = $1",
                &[&job, &json!({"handler": handler})],
            )
            .await?;
        let ManualAdmission::Admitted(claim) = lease.manual(fixture.project, job).await? else {
            anyhow::bail!("expected an admitted run");
        };
        let id = claim.run.id.parse()?;
        let run = timeout(Duration::from_secs(5), async {
            loop {
                let run = Runs::get(&fixture.client, fixture.project, id)
                    .await?
                    .context("run")?;
                if !matches!(run.status, RunStatus::Pending | RunStatus::Running) {
                    return Ok::<_, anyhow::Error>(run);
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        assert_eq!(run.status, RunStatus::Failed);
        let expected = if handler.is_empty() {
            "handler action requires 'handler' in action_config"
        } else {
            "No handler registered: 'unknown-probe'"
        };
        assert_eq!(run.error.as_deref(), Some(expected));
    }
    assert!(
        matches!(peer.try_read(&mut [0; 1]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    lease.stop(LEASE_LOSS_BOUND).await;
    driver.lease_lost().await;
    Ok(())
}

pub(super) async fn machine(fixture: &cron_fixture::TestDb) -> Result<Uuid> {
    let db = &fixture.client;
    let machine = Uuid::new_v4();
    let user = Uuid::new_v4();
    db.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'cron-lease@example.invalid', 'Fixture', 'fixture')",
        &[&user],
    )
    .await?;
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
        &[&machine, &user],
    )
    .await?;
    Ok(machine)
}

fn worker_link(
    generation: u64,
    retire: mpsc::UnboundedSender<Retire>,
) -> Result<(ExchangeDriver, ExchangeClient, tokio::net::UnixStream)> {
    let WorkerSpawn {
        attachment,
        mut child_fds,
        ..
    } = attach(WorkerSession::new(generation).expect("nonzero fixture generation"))?;
    let peer = UnixStream::from(child_fds.remove(0));
    peer.set_nonblocking(true)?;
    let peer = tokio::net::UnixStream::from_std(peer)?;
    let (driver, exchange) = ExchangeDriver::spawn(attachment.link, attachment.session, retire);
    Ok((driver, exchange, peer))
}

async fn native_lease(
    fixture: &cron_fixture::TestDb,
    machine: Uuid,
    worker: watch::Receiver<Option<ExchangeClient>>,
) -> Result<(Arc<CronLease>, Arc<CronSettings>)> {
    handler_lease(fixture, machine, worker, None).await
}

async fn handler_lease(
    fixture: &cron_fixture::TestDb,
    machine: Uuid,
    worker: watch::Receiver<Option<ExchangeClient>>,
    handlers: Option<Arc<crate::cron_runtime::NativeCronHandlers>>,
) -> Result<(Arc<CronLease>, Arc<CronSettings>)> {
    let binding = worker_binding(fixture, worker).with_native_handlers(Vec::new(), handlers);
    recovered_lease(machine, binding).await
}

fn worker_binding(
    fixture: &cron_fixture::TestDb,
    worker: watch::Receiver<Option<ExchangeClient>>,
) -> CronBinding {
    let pool = Arc::clone(&fixture.pool);
    let settings = || CronSettings {
        scheduler: SchedulerConfig::default(),
        running_timeout: Duration::from_secs(1_440),
        shell_pipe_drain_grace: Duration::ZERO,
        check_interval_seconds: 1,
        cleanup_after_days: 7,
    };
    CronBinding::new(
        pool,
        move || Ok(settings()),
        |_, _, _, _| async { panic!("action bypassed the domain worker") },
        |_| async {},
    )
    .with_domain_worker(worker)
}

async fn recovered_lease(
    machine: Uuid,
    binding: CronBinding,
) -> Result<(Arc<CronLease>, Arc<CronSettings>)> {
    let settings = Arc::new((binding.capture)()?);
    let runtime = CronRuntime {
        scheduler: Scheduler::new(machine, Uuid::new_v4()),
    };
    let lease = CronLease::new(
        Arc::new(binding),
        runtime,
        false,
        &super::WriteFence::new("cron-job-fence", 1),
    )?;
    lease.recover().await?;
    Ok((lease, settings))
}

async fn request(peer: &mut tokio::net::UnixStream, op: &str) -> Result<Value> {
    let frame = timeout(
        LEASE_LOSS_BOUND,
        read_frame(peer, MAX_DOMAIN_OP_REQUEST_BYTES),
    )
    .await?
    .map_err(|_| anyhow::anyhow!("read cron worker request"))?;
    let call: Value = serde_json::from_slice(&frame)?;
    assert_eq!(call["body"]["op"], op);
    Ok(call)
}

async fn reply(peer: &mut tokio::net::UnixStream, request: &Value, result: Value) -> Result<()> {
    let bytes = serde_json::to_vec(&json!({
        "protocol_version": WORKER_PROTOCOL_VERSION,
        "generation": request["generation"],
        "operation_id": request["operation_id"],
        "result": result,
    }))?;
    peer.write_all(&u32::try_from(bytes.len())?.to_be_bytes())
        .await?;
    peer.write_all(&bytes).await?;
    Ok(())
}

#[tokio::test]
async fn agent_reply_loss_reconciles_before_the_next_firing() -> Result<()> {
    let Some(fixture) = cron_fixture::TestDb::open().await? else {
        return Ok(());
    };
    let db = &fixture.client;
    let project = fixture.project;
    let machine = machine(&fixture).await?;
    let job = Uuid::new_v4();
    cron_fixture::seed_job(db, job, project, "lost-agent-reply", false, Utc::now()).await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'agent_spawn', action_config = '{\"prompt\":\"fixture\"}'
         WHERE id = $1",
        &[&job],
    )
    .await?;
    let (retire, mut retiring) = mpsc::unbounded_channel();
    let (driver, exchange, mut peer) = worker_link(1, retire.clone())?;
    let (publish, worker) = watch::channel(Some(exchange));
    let (lease, settings) = native_lease(&fixture, machine, worker).await?;
    lease.tick(Arc::clone(&settings)).await?;
    let call = request(&mut peer, "cron.agent_spawn").await?;
    let run: Uuid = serde_json::from_value(call["body"]["params"]["claim"]["run_id"].clone())?;
    peer.into_std()?.shutdown(Shutdown::Both)?;
    timeout(LEASE_LOSS_BOUND, retiring.recv())
        .await?
        .context("retired exchange")?;

    // The run must stay live while the original worker could still persist the child.
    db.execute(
        "UPDATE cron_jobs SET next_run_at = now() WHERE id = $1",
        &[&job],
    )
    .await?;
    lease.tick(Arc::clone(&settings)).await?;
    let runs: i64 = db
        .query_one(
            "SELECT count(*) FROM cron_runs WHERE cron_job_id = $1",
            &[&job],
        )
        .await?
        .get(0);
    assert_eq!(runs, 1);
    let parent = Uuid::new_v4();
    let identity = format!("cron-{job}-{run}-agent-spawn");
    db.execute(
        "INSERT INTO sessions (id, external_id, source, machine_id, project_id, status)
         VALUES ($1, $2, 'cron', $3, $4, 'active')",
        &[&parent, &identity, &machine, &project],
    )
    .await?;
    let candidate = Uuid::new_v4();
    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
         VALUES ($1, $2, $3, 'codex', 'running', 'fixture')",
        &[&candidate, &machine, &parent],
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET enabled = FALSE WHERE id = $1",
        &[&job],
    )
    .await?;
    let (replacement_driver, next_exchange, _replacement_peer) = worker_link(2, retire)?;
    publish.send_replace(Some(next_exchange));
    let hold = timeout(LEASE_LOSS_BOUND, async {
        loop {
            lease.tick(Arc::clone(&settings)).await?;
            let record = Runs::get(db, project, run)
                .await?
                .context("agent cron run")?;
            if record.status != RunStatus::Running {
                return Ok::<_, anyhow::Error>(record);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert_eq!(
        hold.error,
        Some(format!("cron_spawn_identity_held:no_terminal:{candidate}"))
    );
    lease.stop(LEASE_LOSS_BOUND).await;
    driver.drain().await;
    replacement_driver.drain().await;
    Ok(())
}

#[tokio::test]
async fn bound_pipeline_timeout_updates_the_exact_dispatched_run() -> Result<()> {
    if let Some(status) = pipeline_timeout_case(LeaseLoss::Never, false).await? {
        assert_eq!(status, RunStatus::Failed);
    }
    Ok(())
}

#[tokio::test]
async fn late_pipeline_failure_cannot_change_a_run_after_lease_loss() -> Result<()> {
    if let Some(status) = pipeline_timeout_case(LeaseLoss::BeforeTheWrite, false).await? {
        assert_eq!(status, RunStatus::Dispatched);
    }
    Ok(())
}

/// The run's row stays locked for longer than one write may wait.
#[tokio::test]
async fn bound_pipeline_timeout_outlasts_a_held_run() -> Result<()> {
    if let Some(status) = pipeline_timeout_case(LeaseLoss::Never, true).await? {
        assert_eq!(status, RunStatus::Failed);
    }
    Ok(())
}

/// The first write waits for the held row when the lease goes, so only a retry could store.
#[tokio::test]
async fn a_pipeline_failure_is_not_retried_after_lease_loss() -> Result<()> {
    if let Some(status) = pipeline_timeout_case(LeaseLoss::DuringTheWrite, true).await? {
        assert_eq!(status, RunStatus::Dispatched);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum LeaseLoss {
    Never,
    BeforeTheWrite,
    DuringTheWrite,
}

async fn pipeline_timeout_case(loss: LeaseLoss, held: bool) -> Result<Option<RunStatus>> {
    let Some(fixture) = cron_fixture::TestDb::open().await? else {
        return Ok(None);
    };
    let db = &fixture.client;
    let project = fixture.project;
    let machine = machine(&fixture).await?;
    let job = Uuid::new_v4();
    cron_fixture::seed_job(
        db,
        job,
        project,
        "bound-pipeline-timeout",
        false,
        Utc::now(),
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'pipeline',
         action_config = '{\"pipeline_name\":\"fixture\"}' WHERE id = $1",
        &[&job],
    )
    .await?;
    let (retire, _retiring) = mpsc::unbounded_channel();
    let (driver, exchange, mut peer) = worker_link(1, retire)?;
    let (_publish, worker) = watch::channel(Some(exchange));
    let (authority, state) = watch::channel(LeaseState::Active);
    let binding = worker_binding(&fixture, worker).with_authority(state);
    let (lease, settings) = recovered_lease(machine, binding).await?;
    lease.tick(settings).await?;

    let start = request(&mut peer, "cron.pipeline_dispatch").await?;
    let run: Uuid = serde_json::from_value(start["body"]["params"]["claim"]["run_id"].clone())?;
    let execution = Uuid::new_v4();
    db.execute(
        "INSERT INTO pipeline_executions (id, project_id, pipeline_name, status)
         VALUES ($1, $2, 'fixture', 'running')",
        &[&execution, &project],
    )
    .await?;
    db.execute(
        "UPDATE cron_runs SET pipeline_execution_id = $2 WHERE id = $1",
        &[&run, &execution],
    )
    .await?;
    reply(&mut peer, &start, Value::Null).await?;
    let poll = request(&mut peer, "cron.action_poll").await?;
    reply(
        &mut peer,
        &poll,
        json!({
            "status": "dispatched",
            "output": format!("Pipeline dispatched: execution_id={execution}"),
            "pipeline_execution_id": execution,
        }),
    )
    .await?;

    let continuation = request(&mut peer, "cron.pipeline_continue").await?;
    let dispatched = Runs::get(db, project, run)
        .await?
        .context("dispatched run")?;
    assert_eq!(dispatched.status, RunStatus::Dispatched);
    assert_eq!(
        dispatched.pipeline_execution_id.as_deref(),
        Some(execution.to_string().as_str())
    );
    reply(&mut peer, &continuation, Value::Null).await?;
    let poll = request(&mut peer, "cron.pipeline_poll").await?;
    let error = "Pipeline execution timed out after 30s";
    reply(
        &mut peer,
        &poll,
        json!({"status": "timeout", "error": error}),
    )
    .await?;
    let failure = request(&mut peer, "cron.pipeline_failure").await?;
    if held {
        let holder = fixture.connect().await?;
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM cron_runs WHERE id = '{run}' FOR UPDATE"
            ))
            .await?;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(3_500)).await;
            holder.batch_execute("ROLLBACK").await
        });
    }
    assert_eq!(
        failure["body"]["params"],
        json!({
            "project_id": project,
            "execution_id": execution,
            "error": error,
        })
    );
    if loss == LeaseLoss::BeforeTheWrite {
        authority.send_replace(LeaseState::Lost);
    }
    reply(&mut peer, &failure, Value::Null).await?;
    if loss == LeaseLoss::DuringTheWrite {
        tokio::time::sleep(Duration::from_secs(1)).await;
        authority.send_replace(LeaseState::Lost);
    }
    let release = request(&mut peer, "cron.action_release").await?;
    reply(&mut peer, &release, Value::Null).await?;

    let final_run = Runs::get(db, project, run).await?.context("pipeline run")?;
    if loss != LeaseLoss::Never {
        assert_eq!(final_run.error, dispatched.error);
        assert_eq!(
            final_run.pipeline_execution_id,
            dispatched.pipeline_execution_id
        );
    } else {
        assert_eq!(final_run.error.as_deref(), Some(error));
    }
    lease.stop(LEASE_LOSS_BOUND).await;
    driver.drain().await;
    Ok(Some(final_run.status))
}
