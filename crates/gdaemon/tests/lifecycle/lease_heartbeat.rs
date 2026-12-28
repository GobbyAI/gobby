use super::*;
use crate::lease::{Captured, ReplyHold, hub_addr, pool, reply_hold};
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_daemon::lease::LeaseState;

struct RunningLease {
    home: TempDir,
    _abort: AbortOnDrop,
    task: tokio::task::JoinHandle<Result<SupervisorExit>>,
    shutdown: watch::Sender<bool>,
    lease: Arc<NamedLock<ActiveDaemonLease>>,
    state: watch::Receiver<LeaseState>,
    worker: WorkerOps,
    generation: u64,
    hold: ReplyHold,
    token: String,
    application: String,
}

async fn running_lease(
    db: &TestDb,
    answer_timeout: Duration,
    marker: Option<serde_json::Value>,
) -> Result<RunningLease> {
    let hub = hub_addr(&db.url)?;
    let hold = reply_hold(hub.clone()).await?;
    let url = db.url.replacen(&hub, &hold.addr.to_string(), 1);
    ensure!(url != db.url, "the fixture URL names the test hub");
    let token = Uuid::new_v4().to_string();
    let mut lease = ActiveDaemonLease::new(
        pool(&url)?,
        &Uuid::new_v4().to_string(),
        &token,
        LeaseMode::Hub,
    )?
    .with_heartbeat_timeout(answer_timeout);
    ensure!(lease.try_acquire().await?, "fixture must hold the lease");
    let application = lease.application_name().to_owned();
    let state = lease.subscribe();
    let lease = Arc::new(NamedLock::new(lease));
    let home = TempDir::new()?;
    let (script, fixture) = match marker {
        Some(marker) => (
            MARKED_INTENT_EXIT,
            json!({"exit_on_spawn_marker": true, "shutdown_marker": marker}),
        ),
        None => (
            MARKED_SHUTDOWN_SEQUENCE,
            json!({"exit_on_spawn_marker": true, "shutdown_sequence": []}),
        ),
    };
    fs::write(
        home.path().join("fixture.json"),
        serde_json::to_vec(&fixture)?,
    )?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("fixture PID claim")?;
    let argv = backend_argv(script)?;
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
        home,
        _abort: abort,
        task,
        shutdown,
        lease,
        state,
        worker,
        generation,
        hold,
        token,
        application,
    })
}

/// Captures this test thread's WARN lines. `#[tokio::test]` runs one thread, so the supervisor's
/// heartbeat logs here too.
fn warnings() -> (Captured, tracing::subscriber::DefaultGuard) {
    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

/// Takes the gate and returns once the hub's answer to the next heartbeat is held: the time
/// the held query started, measured just after it.
async fn hold_heartbeat(
    hold: &ReplyHold,
) -> Result<(tokio::sync::RwLockWriteGuard<'_, ()>, Instant)> {
    let held = hold.gate.write().await;
    timeout(Duration::from_secs(2), hold.waiting.notified())
        .await
        .context("the hub answered while the gate held the heartbeat reply")?;
    Ok((held, Instant::now()))
}

/// Waits for a milestone only a heartbeat that survives its first round reaches. A lease lost
/// first fails the wait with that loss and when it happened.
async fn before_loss<T>(
    state: &watch::Receiver<LeaseState>,
    started: Instant,
    milestone: &str,
    reached: impl Future<Output = T>,
) -> Result<T> {
    let mut state = state.clone();
    tokio::select! {
        biased;
        value = reached => Ok(value),
        _ = state.wait_for(|state| *state == LeaseState::Lost) => anyhow::bail!(
            "the lease was lost {} ms after the held heartbeat started, before {milestone}",
            started.elapsed().as_millis()
        ),
        () = sleep(Duration::from_secs(20)) => anyhow::bail!("{milestone} never happened"),
    }
}

/// Resolves once a captured line contains `text`.
async fn logged(logs: &Captured, text: &str) {
    while !logs.lines().iter().any(|line| line.contains(text)) {
        sleep(Duration::from_millis(10)).await;
    }
}

/// Resolves once the proxy has accepted more than `seen` connections: a lock check's checkout.
async fn new_connection(hold: &ReplyHold, seen: usize) {
    while hold.accepted.load(std::sync::atomic::Ordering::SeqCst) <= seen {
        sleep(Duration::from_millis(5)).await;
    }
}

/// Waits for `Lost` and returns its time since `started`.
async fn lost_after(state: &mut watch::Receiver<LeaseState>, started: Instant) -> Result<Duration> {
    timeout(
        Duration::from_secs(10),
        state.wait_for(|state| *state == LeaseState::Lost),
    )
    .await
    .context("the lease was never published lost")??;
    Ok(started.elapsed())
}

/// The captured `backend lease lost` line, which carries the loss reason.
fn loss_line(logs: &Captured) -> Result<String> {
    logs.lines()
        .into_iter()
        .find(|line| line.contains("backend lease lost"))
        .context("no backend lease lost line was logged")
}

async fn epoch(db: &TestDb, token: &str) -> Result<i64> {
    Ok(db
        .admin
        .query_one(
            &format!(
                "SELECT fencing_epoch FROM {}.deployment_runtime WHERE deployment_token = $1",
                db.schema
            ),
            &[&token],
        )
        .await?
        .try_get(0)?)
}

async fn terminate_lease_session(db: &TestDb, application: &str) -> Result<()> {
    let ended = db
        .admin
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1",
            &[&application],
        )
        .await?;
    ensure!(ended == 1, "expected one lease session, ended {ended}");
    Ok(())
}

fn contender(db: &TestDb, token: &str) -> Result<ActiveDaemonLease> {
    ActiveDaemonLease::new(
        pool(&db.url)?,
        &Uuid::new_v4().to_string(),
        token,
        LeaseMode::Hub,
    )
}

const ROUND: Duration = Duration::from_millis(300);
/// Four rounds of [`ROUND`].
const HARD: Duration = Duration::from_millis(1_200);
/// Under a bound: the held query started just before its measured start.
const EARLY: Duration = Duration::from_millis(100);
/// Over a bound: publication past a deadline is scheduling latency only.
const LATE: Duration = Duration::from_millis(500);

#[tokio::test]
async fn a_stalled_heartbeat_whose_session_still_holds_the_lock_keeps_the_lease() -> Result<()> {
    database_case(async |db| {
        let (logs, _logs) = warnings();
        let run = running_lease(db, ROUND, None).await?;
        let before = epoch(db, &run.token).await?;
        run.hold.hold_owner_only()?;
        let (held, started) = hold_heartbeat(&run.hold).await?;
        before_loss(
            &run.state,
            started,
            "a lock check that finds the lease session alive",
            logged(&logs, "still holds the lock"),
        )
        .await?;
        assert!(
            !contender(db, &run.token)?.try_acquire().await?,
            "no contender acquires while the lease session holds the lock"
        );
        assert_eq!(
            epoch(db, &run.token).await?,
            before,
            "the fence did not move"
        );
        drop(held);
        let lease = timeout(
            Duration::from_secs(3),
            run.lease.lock_as("test observes heartbeat"),
        )
        .await
        .context("the released reply completes the heartbeat")?;
        assert_eq!(*run.state.borrow(), LeaseState::Active);
        assert_eq!(lease.fence().map(|fence| fence.epoch), Some(before));
        assert!(
            started.elapsed() < HARD,
            "the reply came before the hard deadline"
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
async fn a_heartbeat_stalled_past_the_hard_deadline_loses_the_lease_while_the_lock_is_held()
-> Result<()> {
    database_case(async |db| {
        let (logs, _logs) = warnings();
        let mut run = running_lease(db, ROUND, None).await?;
        run.hold.hold_owner_only()?;
        let (held, started) = hold_heartbeat(&run.hold).await?;
        before_loss(
            &run.state,
            started,
            "a lock check that finds the lease session alive",
            logged(&logs, "still holds the lock"),
        )
        .await?;
        let took = lost_after(&mut run.state, started).await?;
        assert!(
            took >= HARD - EARLY && took <= HARD + LATE,
            "lost after {} ms, outside the hard deadline window",
            took.as_millis()
        );
        let line = loss_line(&logs)?;
        assert!(line.contains("hard deadline"), "{line}");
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
async fn a_dropped_lease_session_loses_the_lease_within_one_round() -> Result<()> {
    database_case(async |db| {
        let round = Duration::from_secs(2);
        let mut run = running_lease(db, round, None).await?;
        let ended = Instant::now();
        terminate_lease_session(db, &run.application).await?;
        let took = lost_after(&mut run.state, ended).await?;
        assert!(
            took < round / 2,
            "a closed session is lost at once, not after {} ms",
            took.as_millis()
        );
        assert_eq!(
            timeout(budget::ESCALATION, run.task).await???,
            SupervisorExit::LeaseLost
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_half_open_lease_session_is_lost_when_the_lock_check_finds_it_gone() -> Result<()> {
    database_case(async |db| {
        let (logs, _logs) = warnings();
        let mut run = running_lease(db, ROUND, None).await?;
        let before = epoch(db, &run.token).await?;
        run.hold.hold_owner_only()?;
        let (held, started) = hold_heartbeat(&run.hold).await?;
        terminate_lease_session(db, &run.application).await?;
        let took = lost_after(&mut run.state, started).await?;
        let line = loss_line(&logs)?;
        assert!(
            line.contains("no longer holds the lock"),
            "lost after {} ms: {line}",
            took.as_millis()
        );
        assert!(
            took >= ROUND - EARLY && took < HARD - EARLY,
            "lost after {} ms, outside the first rounds",
            took.as_millis()
        );
        assert_eq!(
            timeout(budget::ESCALATION, run.task).await???,
            SupervisorExit::LeaseLost
        );
        drop(held);
        let mut successor = contender(db, &run.token)?;
        assert!(
            successor.try_acquire().await?,
            "the freed lock is taken over"
        );
        assert_eq!(epoch(db, &run.token).await?, before + 1);
        successor.release().await
    })
    .await
}

#[tokio::test]
async fn an_inconclusive_lock_check_waits_and_the_hard_deadline_loses_the_lease() -> Result<()> {
    database_case(async |db| {
        let (logs, _logs) = warnings();
        let mut run = running_lease(db, ROUND, None).await?;
        let (held, started) = hold_heartbeat(&run.hold).await?;
        before_loss(
            &run.state,
            started,
            "an inconclusive lock check",
            logged(&logs, "lock check was inconclusive"),
        )
        .await?;
        let took = lost_after(&mut run.state, started).await?;
        assert!(
            took >= HARD - EARLY && took <= HARD + LATE,
            "lost after {} ms, outside the hard deadline window",
            took.as_millis()
        );
        let line = loss_line(&logs)?;
        assert!(line.contains("hard deadline"), "{line}");
        assert!(
            !logs
                .lines()
                .iter()
                .any(|line| line.contains("no longer holds the lock")),
            "an unanswered lock check is never read as absence"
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
async fn a_transition_during_a_lock_check_keeps_the_original_answer_window() -> Result<()> {
    database_case(async |db| {
        let (logs, _logs) = warnings();
        let run = running_lease(
            db,
            Duration::from_secs(2),
            Some(json!({"intent": "restart"})),
        )
        .await?;
        let (held, started) = hold_heartbeat(&run.hold).await?;
        let seen = run.hold.accepted.load(std::sync::atomic::Ordering::SeqCst);
        before_loss(
            &run.state,
            started,
            "a lock check's checkout",
            new_connection(&run.hold, seen),
        )
        .await?;
        fs::write(run.home.path().join("release-marker-exit"), "")?;
        let exit = timeout(Duration::from_secs(6), run.task)
            .await
            .context("the transition ends the heartbeat at its original window")???;
        let proxy_elapsed = started.elapsed();
        assert_eq!(exit, SupervisorExit::LeaseLost);
        let warnings = logs.lines();
        let elapsed_ms = warnings.iter().find_map(|line| {
            let (_, elapsed) =
                line.split_once("lease heartbeat unanswered at its transition deadline (")?;
            elapsed.strip_suffix(" ms)")?.parse::<u64>().ok()
        });
        let took = Duration::from_millis(
            elapsed_ms
                .with_context(|| format!("expected a transition-deadline loss: {warnings:?}"))?,
        );
        let window = Duration::from_secs(5);
        assert!(
            took >= window - EARLY && took <= window + LATE,
            "exited after {} ms, outside the five-second transition window",
            took.as_millis()
        );
        assert!(
            proxy_elapsed <= window + LATE,
            "the original reply was held for {} ms before exit",
            proxy_elapsed.as_millis()
        );
        drop(held);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_reply_during_a_lock_check_completes_the_heartbeat() -> Result<()> {
    database_case(async |db| {
        // Four-second rounds: the lock check is bounded by one round from its start, which comes
        // just before the proxy accepts its connection, so it expires at most one round after
        // `checking`, earlier by its connect time. The owner's reply must be accepted within half
        // a round of `checking`; the decisive witness is that no check verdict was logged.
        let (logs, _logs) = warnings();
        let round = Duration::from_secs(4);
        let run = running_lease(db, round, None).await?;
        run.hold.hold_owner_only()?;
        let check_held = run.hold.others.write().await;
        let (held, started) = hold_heartbeat(&run.hold).await?;
        let seen = run.hold.accepted.load(std::sync::atomic::Ordering::SeqCst);
        before_loss(
            &run.state,
            started,
            "a lock check's checkout",
            new_connection(&run.hold, seen),
        )
        .await?;
        let checking = Instant::now();
        // Only the owner's reply is released; the lock check's replies stay held.
        drop(held);
        let lease = timeout(round / 2, run.lease.lock_as("test observes heartbeat"))
            .await
            .context("the owner's reply completes the heartbeat while the lock check is pending")?;
        let accepted = checking.elapsed();
        assert_eq!(*run.state.borrow(), LeaseState::Active);
        assert!(lease.fence().is_some(), "the heartbeat kept its authority");
        assert!(
            accepted < round / 2,
            "the reply was accepted {} ms after the lock check's checkout, \
             not within half of the check's round",
            accepted.as_millis()
        );
        // The held check can end only by expiring, which logs a verdict: none was handled.
        let verdicts: Vec<String> = logs
            .lines()
            .into_iter()
            .filter(|line| line.contains("lease heartbeat unanswered"))
            .collect();
        assert!(
            verdicts.is_empty(),
            "the reply was accepted after a lock check verdict: {verdicts:?}"
        );
        drop(check_held);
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
async fn a_late_heartbeat_keeps_the_lease_and_worker_generation() -> Result<()> {
    database_case(async |db| {
        let mut run = running_lease(db, Duration::from_secs(30), None).await?;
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
async fn an_unanswered_heartbeat_with_no_lock_check_loses_the_lease_at_the_hard_deadline()
-> Result<()> {
    database_case(async |db| {
        let answer_timeout = Duration::from_millis(500);
        let hard = answer_timeout * 4;
        let mut run = running_lease(db, answer_timeout, None).await?;
        let (held, started) = hold_heartbeat(&run.hold).await?;
        let took = lost_after(&mut run.state, started).await?;
        assert!(
            took >= hard - EARLY && took <= hard + LATE,
            "lost after {} ms; with every reply held the loss waits for the hard deadline of \
             four configured rounds",
            took.as_millis()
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
        let run = running_lease(db, Duration::from_secs(30), None).await?;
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

async fn marker_transition_with_a_held_reply(
    db: &TestDb,
    marker: serde_json::Value,
) -> Result<SupervisorExit> {
    let mut run = running_lease(db, Duration::from_secs(30), Some(marker)).await?;
    let held = run.hold.gate.write().await;
    timeout(Duration::from_secs(2), run.hold.waiting.notified())
        .await
        .context("the hub answered while the gate held the heartbeat reply")?;
    let reply_held_since = Instant::now();
    assert!(
        timeout(
            Duration::from_millis(3_500),
            run.state.wait_for(|state| *state != LeaseState::Active),
        )
        .await
        .is_err(),
        "the lease must be active before the worker publishes the marker"
    );
    fs::write(run.home.path().join("release-marker-exit"), "")?;
    let exit = timeout(Duration::from_secs(4), run.task)
        .await
        .context("the transition uses the original deadline measured from query start")???;
    assert!(
        reply_held_since.elapsed() >= Duration::from_secs(4),
        "the transition gives the in-flight reply its remaining answer window"
    );
    assert_eq!(fs::read_to_string(run.home.path().join("starts"))?, "a");
    drop(held);
    Ok(exit)
}

#[tokio::test]
async fn marker_only_stop_keeps_the_original_heartbeat_deadline() -> Result<()> {
    database_case(async |db| {
        let exit = marker_transition_with_a_held_reply(db, json!({"intent": "stop"})).await?;
        assert_eq!(exit, SupervisorExit::Stopped);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn terminal_restart_keeps_the_original_heartbeat_deadline() -> Result<()> {
    database_case(async |db| {
        let exit = marker_transition_with_a_held_reply(
            db,
            json!({"intent": "restart", "details": {"drain_terminals": true}}),
        )
        .await?;
        assert_eq!(exit, SupervisorExit::RestartTerminals);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn backend_restart_keeps_the_original_heartbeat_deadline() -> Result<()> {
    database_case(async |db| {
        let exit = marker_transition_with_a_held_reply(db, json!({"intent": "restart"})).await?;
        assert_eq!(exit, SupervisorExit::LeaseLost);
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
