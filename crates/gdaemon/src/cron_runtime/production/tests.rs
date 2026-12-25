use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, LeaseState, PublishRefused, config_channel,
};
use gobby_core::postgres_pool::PoolSettings;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::scheduler::Scheduler;
use tokio::time::timeout;

use super::*;
use crate::cron_runtime::{CronLease, CronRuntime, test_support::TestDb};

#[derive(Default)]
struct RefusingPublisher(Mutex<Vec<Value>>);

impl FramePublisher for RefusingPublisher {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        assert_eq!(frames, [filter.to_string()]);
        self.0.lock().unwrap().push(filter.clone());
        Err(PublishRefused)
    }
}

#[tokio::test]
async fn production_shell_uses_checkout_and_publishes_only_committed_output() -> Result<()> {
    let fixture = TestDb::open().await?.context("isolated hub required")?;
    let home = tempfile::tempdir()?;
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700))?;
    let checkout = home.path().join("checkout");
    std::fs::create_dir(&checkout)?;
    std::fs::write(checkout.join("probe"), "checkout-marker")?;
    let machine = Uuid::new_v4();
    let user = Uuid::new_v4();
    let project = fixture.project;
    let db = &fixture.client;
    db.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'cron@example.invalid', 'fixture', 'fixture')", &[&user]).await?;
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
        &[&machine, &user],
    )
    .await?;
    db.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&machine, &project, &checkout.to_str().context("checkout")?],
    )
    .await?;
    let job = Uuid::new_v4();
    crate::cron_runtime::test_support::seed_job(db, job, project, "shell-probe", false, Utc::now())
        .await?;
    let command = json!({"command": "/bin/sh", "args": ["-c",
        "test -z \"${DATABASE_URL+x}${GOBBY_DAEMON_TOKEN+x}\" && cat probe"]});
    db.execute(
        "UPDATE cron_jobs SET action_config = $2 WHERE id = $1",
        &[&job, &command],
    )
    .await?;
    let pool = Arc::new(Pool::build(
        fixture.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-cron-probe".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let publisher = Arc::new(RefusingPublisher::default());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    let (started, mut handler_started) = watch::channel(false);
    let mut handlers = NativeCronHandlers::default();
    handlers.register("probe-stuck", move |_, _, _| {
        started.send_replace(true);
        std::future::pending()
    })?;
    extensions.insert(handlers);
    let activation = [ActivationEntry::<()> {
        family: &gobby_cron::family::CRON,
        backend: RouteBackend::Native,
    }];
    install_output_files(&mut extensions, home.path(), &activation);
    let files = extensions
        .get::<OutputFiles>()
        .context("private output root")?;
    let (authority, lease_watch) = watch::channel(LeaseState::Standby);
    let unavailable = FamilyContext::new(ContextParts {
        publisher: publisher.clone(),
        backend: None,
        lease: Some(lease_watch.clone()),
        budget: None,
        serve_pool: Some(pool.clone()),
        config: config.clone(),
        home: home.path().to_owned(),
        degraded: DegradedServices::default(),
        config_publisher: config_publisher.clone(),
        startup: None,
        extensions: Extensions::new(),
    });
    check_output_schema(&unavailable, &activation).await;
    assert!(
        unavailable
            .degraded()
            .contains("native_cron_missing_output_schema")
    );
    assert!(!scheduler_cut(&unavailable));
    // Match the isolated output contract in gcron/tests/service_contract.rs.
    db.batch_execute(
        "ALTER TABLE cron_runs
            ADD COLUMN IF NOT EXISTS output_bytes_seen BIGINT,
            ADD COLUMN IF NOT EXISTS output_truncated BOOLEAN,
            ADD COLUMN IF NOT EXISTS output_raw_ref TEXT",
    )
    .await?;
    let ctx = FamilyContext::new(ContextParts {
        publisher: publisher.clone(),
        backend: None,
        lease: Some(lease_watch.clone()),
        budget: None,
        serve_pool: Some(pool.clone()),
        config,
        home: home.path().to_owned(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let binding = compose(
        &ctx,
        pool.clone(),
        files.clone(),
        watch::channel(None).1,
        vec!["probe-unavailable", "probe-stuck"],
        lease_watch,
    );
    let runtime = CronRuntime {
        scheduler: Scheduler::new(machine, Uuid::new_v4()),
    };
    let lease = CronLease::new(Arc::new(binding), runtime, false);
    assert!(lease.recover().await.is_err());
    assert!(lease.manual(project, job).await.is_err());
    assert!(
        lease
            .tick(Arc::new(capture(&ctx.config_epoch().active_values)?))
            .await
            .is_err()
    );
    assert!(publisher.0.lock().unwrap().is_empty());
    authority.send_replace(LeaseState::Active);
    lease.recover().await?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, job).await? else {
        anyhow::bail!("expected a shell claim");
    };
    let id: Uuid = claim.run.id.parse()?;
    let event = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(event) = publisher.0.lock().unwrap().first().cloned() {
                break event;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("shell event missing")?;
    let run = Runs::get(db, project, id).await?.context("committed run")?;
    assert_eq!(run.status, RunStatus::Completed);
    let receipt = db
        .query_one(
            "SELECT output_bytes_seen, output_truncated, output_raw_ref
             FROM cron_runs WHERE id = $1",
            &[&id],
        )
        .await?;
    assert_eq!(receipt.get::<_, i64>(0), 15);
    assert!(!receipt.get::<_, bool>(1));
    assert_eq!(receipt.get::<_, String>(2), format!("cron/{id}/output.raw"));
    assert_eq!(event["type"], "cron_event");
    assert_eq!(event["event"], "run_completed");
    assert_eq!(event["job_name"], "shell-probe");
    assert_eq!(event["run"], serde_json::to_value(&run)?);
    let output = home
        .path()
        .join("cron")
        .join(id.to_string())
        .join("output.raw");
    assert_eq!(std::fs::read_to_string(&output)?, "checkout-marker");
    assert_eq!(output.metadata()?.permissions().mode() & 0o077, 0);
    let subdir = checkout.join("subdir");
    std::fs::create_dir(&subdir)?;
    std::fs::write(subdir.join("probe"), "explicit-marker")?;
    let explicit = Uuid::new_v4();
    crate::cron_runtime::test_support::seed_job(
        db,
        explicit,
        project,
        "explicit",
        false,
        Utc::now(),
    )
    .await?;
    let command = json!({"command": "/bin/cat", "args": ["probe"], "cwd": subdir});
    db.execute(
        "UPDATE cron_jobs SET action_config = $2 WHERE id = $1",
        &[&explicit, &command],
    )
    .await?;
    db.execute(
        "DELETE FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
        &[&machine, &project],
    )
    .await?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, explicit).await? else {
        anyhow::bail!("expected explicit cwd claim");
    };
    timeout(Duration::from_secs(10), async {
        while publisher.0.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let explicit_run = Runs::get(db, project, claim.run.id.parse()?)
        .await?
        .context("explicit run")?;
    assert_eq!(explicit_run.output.as_deref(), Some("explicit-marker"));
    db.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
        &[&machine, &project, &checkout.to_str().context("checkout")?],
    )
    .await?;
    let missing = Uuid::new_v4();
    crate::cron_runtime::test_support::seed_job(db, missing, project, "missing", false, Utc::now())
        .await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'handler', action_config = $2 WHERE id = $1",
        &[&missing, &json!({"handler":"probe-unavailable"})],
    )
    .await?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, missing).await? else {
        anyhow::bail!("expected handler claim");
    };
    let missing_id: Uuid = claim.run.id.parse()?;
    timeout(Duration::from_secs(10), async {
        while publisher.0.lock().unwrap().len() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("missing handler failure event")?;
    let failed = Runs::get(db, project, missing_id)
        .await?
        .context("failed run")?;
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(
        failed.error.as_deref(),
        Some("native_cron_handler_unavailable")
    );
    let timed = Uuid::new_v4();
    crate::cron_runtime::test_support::seed_job(db, timed, project, "timeout", false, Utc::now())
        .await?;
    let command = json!({"command": "/bin/sh", "args": ["-c",
        "trap '' TERM; /bin/sleep 30 & printf '%s' \"$!\" > timed-child; wait"], "timeout_seconds": 1});
    db.execute(
        "UPDATE cron_jobs SET action_config = $2 WHERE id = $1",
        &[&timed, &command],
    )
    .await?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, timed).await? else {
        anyhow::bail!("expected timeout claim");
    };
    let timed_id: Uuid = claim.run.id.parse()?;
    timeout(Duration::from_secs(10), async {
        while publisher.0.lock().unwrap().len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("timeout failure event")?;
    let failed = Runs::get(db, project, timed_id)
        .await?
        .context("timed out run")?;
    assert_eq!(failed.status, RunStatus::Failed);
    assert_eq!(
        failed.error.as_deref(),
        Some("Shell command timed out after 1s")
    );
    let child = std::fs::read_to_string(checkout.join("timed-child"))?.parse::<u32>()?;
    assert_exited(child).await?;

    let running = Uuid::new_v4();
    crate::cron_runtime::test_support::seed_job(db, running, project, "running", false, Utc::now())
        .await?;
    let command = json!({"command": "/bin/sh", "args": ["-c",
        "trap '' TERM; /bin/sleep 30 & printf '%s' \"$!\" > live-child; printf '%s' \"$$\" > started; wait"]});
    db.execute(
        "UPDATE cron_jobs SET action_config = $2 WHERE id = $1",
        &[&running, &command],
    )
    .await?;
    let ManualAdmission::Admitted(claim) = lease.manual(project, running).await? else {
        anyhow::bail!("expected live shell claim");
    };
    let running_id: Uuid = claim.run.id.parse()?;
    let marker = checkout.join("started");
    let pid = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&marker)
                && let Ok(pid) = text.parse::<u32>()
            {
                break pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("live shell marker")?;
    let child = std::fs::read_to_string(checkout.join("live-child"))?.parse::<u32>()?;
    let stale = Uuid::new_v4();
    crate::cron_runtime::test_support::seed_job(db, stale, project, "stale", false, Utc::now())
        .await?;
    let stuck = Uuid::new_v4();
    crate::cron_runtime::test_support::seed_job(db, stuck, project, "stuck", false, Utc::now())
        .await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'handler', action_config = $2 WHERE id = $1",
        &[&stuck, &json!({"handler": "probe-stuck"})],
    )
    .await?;
    let ManualAdmission::Admitted(_) = lease.manual(project, stuck).await? else {
        anyhow::bail!("expected live handler claim");
    };
    timeout(
        Duration::from_secs(5),
        handler_started.wait_for(|started| *started),
    )
    .await??;
    authority.send_replace(LeaseState::Lost);
    assert_exited(pid).await?;
    assert_exited(child).await?;
    assert!(
        lease
            .complete(running_id, RunOutcome::Completed)
            .await
            .is_err()
    );
    let run = Runs::get(db, project, running_id)
        .await?
        .context("stale run")?;
    assert!(matches!(
        run.status,
        RunStatus::Pending | RunStatus::Running
    ));
    assert!(
        lease
            .tick(Arc::new(capture(&ctx.config_epoch().active_values)?))
            .await
            .is_err()
    );
    assert!(lease.manual(project, stale).await.is_err());
    assert!(
        lease
            .complete(id, RunOutcome::Failed("stale completion".into()))
            .await
            .is_err()
    );
    let count: i64 = db
        .query_one(
            "SELECT count(*) FROM cron_runs WHERE cron_job_id = $1",
            &[&stale],
        )
        .await?
        .get(0);
    assert_eq!(count, 0);
    let deadline = crate::lifecycle::worker_exchange::LEASE_LOSS_BOUND + Duration::from_secs(2);
    timeout(deadline, lease.stop(deadline)).await?;
    let mut successor = lease.successor(Uuid::new_v4())?;
    let mut connection = fixture.connect().await?;
    successor.recover(&mut connection, Utc::now()).await?;
    assert_eq!(publisher.0.lock().unwrap().len(), 4);
    Ok(())
}

async fn assert_exited(pid: u32) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        while tokio::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .await?
            .success()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("shell process exit")?
}

#[test]
fn settings_use_one_epoch_and_next_capture_sees_changes() -> Result<()> {
    let mut values = serde_json::Map::new();
    let first = capture(&values)?;
    values.insert("cron.running_timeout_seconds".into(), json!(300));
    values.insert("cron.stale_run_grace_seconds".into(), json!(42));
    values.insert("cron.enabled".into(), json!(false));
    values.insert("cron.check_interval_seconds".into(), json!(90));
    values.insert("cron.max_concurrent_jobs".into(), json!(2));
    values.insert("cron.cleanup_after_days".into(), json!(4));
    values.insert("cron.backoff_delays".into(), json!([11, 22]));
    let next = capture(&values)?;
    assert_eq!(first.scheduler.stale_run_timeout_seconds, 1560);
    assert!(first.scheduler.enabled);
    assert_eq!(next.running_timeout, Duration::from_secs(300));
    assert_eq!(next.scheduler.stale_run_timeout_seconds, 342);
    assert!(!next.scheduler.enabled);
    assert_eq!(next.check_interval_seconds, 90);
    assert_eq!(next.scheduler.max_concurrent_jobs, 2);
    assert_eq!(next.cleanup_after_days, 4);
    assert_eq!(next.scheduler.backoff_delays, [11, 22]);
    values.insert("cron.check_interval_seconds".into(), json!(1));
    assert_eq!(capture(&values)?.check_interval_seconds, 60);
    values.insert("cron.running_timeout_seconds".into(), json!(59));
    assert!(capture(&values).is_err());
    Ok(())
}
