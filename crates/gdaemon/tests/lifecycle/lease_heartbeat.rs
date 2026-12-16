use super::*;
use crate::lease::{ReplyHold, hub_addr, pool, reply_hold};
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_daemon::lease::LeaseState;

struct RunningLease {
    _home: TempDir,
    _abort: AbortOnDrop,
    task: tokio::task::JoinHandle<Result<SupervisorExit>>,
    shutdown: watch::Sender<bool>,
    lease: Arc<NamedLock<ActiveDaemonLease>>,
    state: watch::Receiver<LeaseState>,
    worker: WorkerOps,
    generation: u64,
    hold: ReplyHold,
}

async fn running_lease(db: &TestDb, answer_timeout: Duration) -> Result<RunningLease> {
    let hub = hub_addr(&db.url)?;
    let hold = reply_hold(hub.clone()).await?;
    let url = db.url.replacen(&hub, &hold.addr.to_string(), 1);
    ensure!(url != db.url, "the fixture URL names the test hub");
    let mut lease = ActiveDaemonLease::new(
        pool(&url)?,
        &Uuid::new_v4().to_string(),
        &Uuid::new_v4().to_string(),
        LeaseMode::Hub,
    )?
    .with_heartbeat_timeout(answer_timeout);
    ensure!(lease.try_acquire().await?, "fixture must hold the lease");
    let state = lease.subscribe();
    let lease = Arc::new(NamedLock::new(lease));
    let home = TempDir::new()?;
    fs::write(
        home.path().join("fixture.json"),
        r#"{"exit_on_spawn_marker":true,"shutdown_sequence":[]}"#,
    )?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("fixture PID claim")?;
    let argv = backend_argv(MARKED_SHUTDOWN_SEQUENCE)?;
    let mut config = backend_config(home.path(), &argv)?;
    config
        .environment
        .insert("HOME".into(), home.path().as_os_str().to_owned());
    marked_worker_environment()?(&mut config);
    config.heartbeat_interval = Duration::from_millis(100);
    let mut supervisor =
        BackendSupervisor::with_runner(Some(Arc::clone(&lease)), claim, config, RunnerMode::Rust);
    let worker = supervisor.worker_ops();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(async move { supervisor.run(rx).await });
    let abort = AbortOnDrop(task.abort_handle());
    let generation = timeout(
        Duration::from_secs(30),
        next_marked_generation(&worker, None),
    )
    .await
    .context("waiting for the marked worker to attach")?;
    Ok(RunningLease {
        _home: home,
        _abort: abort,
        task,
        shutdown,
        lease,
        state,
        worker,
        generation,
        hold,
    })
}

#[tokio::test]
async fn a_late_heartbeat_keeps_the_lease_and_worker_generation() -> Result<()> {
    database_case(async |db| {
        let mut run = running_lease(db, Duration::from_secs(30)).await?;
        let held = run.hold.gate.write().await;
        timeout(Duration::from_secs(2), run.hold.waiting.notified())
            .await
            .context("the hub answered while the gate held the heartbeat reply")?;
        assert!(
            timeout(
                Duration::from_millis(5_500),
                run.state.wait_for(|state| *state != LeaseState::Active),
            )
            .await
            .is_err(),
            "a reply delayed beyond the old five-second bound must keep the lease"
        );
        drop(held);
        // The in-flight heartbeat owns this lock until it has processed the reply.
        let lease = timeout(
            Duration::from_secs(3),
            run.lease.lock_as("test observes heartbeat"),
        )
        .await
        .context("the delayed reply completes the heartbeat")?;
        assert_eq!(*run.state.borrow(), LeaseState::Active);
        assert!(
            lease.fence().is_some(),
            "the heartbeat restored the held authority"
        );
        assert_eq!(
            run.worker.current().map(|client| client.generation()),
            Some(run.generation)
        );
        drop(lease);
        run.shutdown.send(true)?;
        assert_eq!(
            timeout(budget::ESCALATION, run.task).await???,
            SupervisorExit::Stopped
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_unanswered_heartbeat_loses_the_lease_at_the_configured_deadline() -> Result<()> {
    database_case(async |db| {
        let answer_timeout = Duration::from_secs(2);
        let mut run = running_lease(db, answer_timeout).await?;
        let request_window = Instant::now();
        let held = run.hold.gate.write().await;
        timeout(Duration::from_secs(1), run.hold.waiting.notified())
            .await
            .context("the hub answered while the gate held the heartbeat reply")?;
        assert!(
            timeout(
                Duration::from_secs(3),
                run.state.wait_for(|state| *state == LeaseState::Lost)
            )
            .await
            .is_ok_and(|result| result.is_ok()),
            "the configured two-second answer deadline must expire before the old five-second bound"
        );
        assert!(
            request_window.elapsed() >= answer_timeout - budget::RUST_MARGIN,
            "loss must wait for the configured deadline"
        );
        drop(held);
        assert_eq!(
            timeout(budget::ESCALATION, run.task).await???,
            SupervisorExit::LeaseLost
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn committed_stop_does_not_wait_for_a_held_heartbeat_answer() -> Result<()> {
    database_case(async |db| {
        let run = running_lease(db, Duration::from_secs(30)).await?;
        let held = run.hold.gate.write().await;
        timeout(Duration::from_secs(2), run.hold.waiting.notified())
            .await
            .context("the hub answered while the gate held the heartbeat reply")?;
        run.shutdown.send(true)?;
        assert_eq!(
            timeout(budget::TEARDOWN + budget::ENTRY_SLACK, run.task)
                .await
                .context(
                    "a responsive worker stops within the teardown budget with the reply held"
                )???,
            SupervisorExit::Stopped
        );
        drop(held);
        Ok(())
    })
    .await
}

#[test]
fn the_heartbeat_answer_timeout_defaults_to_thirty_seconds() -> Result<()> {
    let bootstrap = parse_hub_database_bootstrap("{}")?.context("bootstrap mapping")?;
    assert_eq!(bootstrap.lease_heartbeat_timeout, Duration::from_secs(30));
    Ok(())
}

#[test]
fn the_heartbeat_answer_timeout_is_read_from_bootstrap() -> Result<()> {
    let bootstrap = parse_hub_database_bootstrap("lease_heartbeat_timeout_seconds: 9")?
        .context("bootstrap mapping")?;
    assert_eq!(bootstrap.lease_heartbeat_timeout, Duration::from_secs(9));
    Ok(())
}

#[test]
fn invalid_heartbeat_answer_timeouts_name_the_bootstrap_key() {
    for value in ["0", "-1", "0.5", "null", "false", "\"9\"", "4294967296"] {
        let result =
            parse_hub_database_bootstrap(&format!("lease_heartbeat_timeout_seconds: {value}"));
        let error = result.expect_err("an invalid heartbeat answer timeout must be refused");
        assert!(
            error
                .to_string()
                .contains("lease_heartbeat_timeout_seconds"),
            "{value}: {error}"
        );
    }
}
