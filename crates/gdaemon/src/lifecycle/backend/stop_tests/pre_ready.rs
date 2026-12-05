//! Stops and lease loss while the startup future owns a worker exchange.

use std::os::unix::process::ExitStatusExt as _;

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tokio::time::timeout;
use tokio_postgres::NoTls;

use super::*;
use crate::lease::{ActiveDaemonLease, LeaseMode, NamedLock};
use crate::lifecycle::backend::stop::{DrainOutcome, FlightDisposition};
use crate::lifecycle::shutdown_intent::ExitReadHold;

mod readiness;

const DRAIN: &str = "recovery.hook_inbox_drain";
const SIGNAL_BOUND: Duration = Duration::from_millis(500);

async fn signal_time(home: &Path, trigger_ms: u64) -> u64 {
    assert!(
        wait_until(SIGNAL_BOUND, || sigterm_ms(home, 1).is_some()).await,
        "generation 1 received SIGTERM within half a second of the trigger"
    );
    let signal = sigterm_ms(home, 1).expect("observed SIGTERM");
    assert!((trigger_ms..=trigger_ms + 500).contains(&signal));
    signal
}

async fn drain_report(drain: &mut watch::Receiver<Option<DrainOutcome>>) -> DrainOutcome {
    let outcome = timeout(
        budget::WORKER_WAIT + Duration::from_secs(2),
        drain.wait_for(Option::is_some),
    )
    .await;
    assert!(
        matches!(&outcome, Ok(Ok(_))),
        "the drain reported its result within its budget"
    );
    outcome.unwrap().unwrap().expect("observed drain")
}

/// The kill lands WORKER_WAIT after the supervisor sent SIGTERM. The send is bounded by the
/// trigger below and by the worker's recorded receipt above, which its handler writes after
/// the send: so the kill is no earlier than the wait past the trigger, and no later than the
/// wait past the receipt.
fn assert_worker_deadline(lines: &Lines, trigger_ms: u64, signal_ms: u64) {
    let killed_at = lines
        .phase_at("stop phase worker_terminated")
        .expect("W2 ended");
    let kill_wall_ms =
        wall_ms().saturating_sub(u64::try_from(killed_at.elapsed().as_millis()).unwrap());
    let from_trigger = kill_wall_ms.saturating_sub(trigger_ms);
    let from_receipt = kill_wall_ms.saturating_sub(signal_ms);
    assert!(
        from_trigger >= 27_850 && from_receipt <= 28_500,
        "kill was {from_trigger} ms after the trigger and {from_receipt} ms after SIGTERM's receipt"
    );
}

#[tokio::test]
async fn stop_during_handshake_sigterms_within_half_a_second() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path();
    let mut supervisor = stop_supervisor(path, &json!({"park_create": true}));
    let stop = supervisor.stop_control();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(
                life.wait(SPAWN_WAIT, || path.join("create-parked").exists())
                    .await
            );
            let request = commit(&stop, http_stop());
            signal_time(path, request.ms).await;
        })
        .await;
    assert_eq!(exit?, SupervisorExit::Stopped);
    Ok(())
}

#[tokio::test]
async fn recovery_invoke_in_flight_at_stop_is_moved_not_dropped() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path();
    let script = json!({"on_sigterm": "ignore", DRAIN: {"park": true},
        "exit_after": DRAIN, "exit_delay_ms": 0});
    let mut supervisor = stop_supervisor(path, &script);
    let stop = supervisor.stop_control();
    let mut drain = supervisor.last_drain.subscribe();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(
                life.wait(SPAWN_WAIT, || path.join("op-parked").exists())
                    .await
            );
            let request = commit(&stop, http_stop());
            signal_time(path, request.ms).await;
            std::fs::write(path.join("op-release"), b"").expect("let the committed exchange reply");
            let outcome = drain_report(&mut drain).await;
            assert_eq!(outcome.in_flight, FlightDisposition::Moved);
            assert!(
                outcome.status.success(),
                "the worker flushed its held reply and exited cleanly"
            );
        })
        .await;
    assert_eq!(exit?, SupervisorExit::Stopped);
    Ok(())
}

#[derive(Clone, Copy)]
enum RecoveryFault {
    Hang,
    PartialFrame,
}

impl RecoveryFault {
    fn script(self) -> Value {
        json!({"by_spawn": {"1": {
            "recovery_frame_fault": {"op": DRAIN, "partial": matches!(self, Self::PartialFrame)},
            "on_sigterm": "ignore", "linger_after_eof": true
        }}})
    }
}

#[derive(Clone, Copy)]
enum Trigger {
    Stop,
    LeaseLoss,
}

async fn fault_drains(fault: RecoveryFault, trigger: Trigger) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path();
    let mut config = stop_config(path, &fault.script());
    config.heartbeat_interval = Duration::from_millis(20);
    let database;
    let (lease, loss) = if matches!(trigger, Trigger::LeaseLoss) {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        database = start_run_database(&guard)?;
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        let connection = tokio::spawn(connection);
        client
            .batch_execute(
                "CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, \
             fencing_epoch bigint NOT NULL, grant_signing_secret text NOT NULL, \
             epoch_updated_at timestamptz NOT NULL)",
            )
            .await?;
        drop(client);
        connection.await??;
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-recovery-interruption-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let mut lease = ActiveDaemonLease::new(Arc::new(pool), "test", "test", LeaseMode::Hub)?;
        assert!(lease.try_acquire().await?);
        let loss = lease.loss();
        (Some(Arc::new(NamedLock::new(lease))), Some(loss))
    } else {
        (None, None)
    };
    let mut supervisor =
        BackendSupervisor::with_runner(lease, claim(path), config, RunnerMode::Rust)
            .with_recovery(recovery_driver(Vec::new()));
    let stop = supervisor.stop_control();
    let mut drain = supervisor.last_drain.subscribe();
    let life = Lifetime::new();
    let lines = logs();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(
                life.wait(SPAWN_WAIT, || records(path).iter().any(
                    |entry| entry["spawn"] == 1 && entry["kind"] == "recovery_fault"
                ))
                .await,
                "generation 1 reached its scripted recovery fault"
            );
            let trigger_ms = match trigger {
                Trigger::Stop => commit(&stop, http_stop()).ms,
                Trigger::LeaseLoss => {
                    let now = wall_ms();
                    loss.expect("the fixture holds its lease").publish();
                    now
                }
            };
            let signal_ms = signal_time(path, trigger_ms).await;
            let outcome = drain_report(&mut drain).await;
            assert_eq!(outcome.in_flight, FlightDisposition::Moved);
            assert_eq!(outcome.status.signal(), Some(libc::SIGKILL));
            assert_worker_deadline(&lines, trigger_ms, signal_ms);
        })
        .await;
    let expected = match trigger {
        Trigger::Stop => SupervisorExit::Stopped,
        Trigger::LeaseLoss => SupervisorExit::LeaseLost,
    };
    assert_eq!(exit?, expected);
    assert!(
        !records(path)
            .iter()
            .any(|entry| entry["spawn"] == 1 && entry["kind"] == "after_recovery_fault"),
        "no subsequent frame reached generation 1's attachment"
    );
    Ok(())
}

#[tokio::test]
async fn permanent_recovery_hang_at_stop() -> anyhow::Result<()> {
    fault_drains(RecoveryFault::Hang, Trigger::Stop).await
}

#[tokio::test]
async fn stalled_partial_frame_at_stop() -> anyhow::Result<()> {
    fault_drains(RecoveryFault::PartialFrame, Trigger::Stop).await
}

#[tokio::test]
async fn permanent_recovery_hang_at_lease_loss() -> anyhow::Result<()> {
    fault_drains(RecoveryFault::Hang, Trigger::LeaseLoss).await
}

#[tokio::test]
async fn stalled_partial_frame_at_lease_loss() -> anyhow::Result<()> {
    fault_drains(RecoveryFault::PartialFrame, Trigger::LeaseLoss).await
}

#[tokio::test]
async fn stop_during_backoff_starts_within_half_a_second() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let publish = TestPublish::new(Write::Real);
    let mut supervisor =
        stop_supervisor(home.path(), &crash_script()).with_marker_publish(publish.clone());
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(backoff_entered(&mut status).await);
            let request = commit(&control, http_stop());
            assert!(
                wait_until(SIGNAL_BOUND, || publish.calls() > 0).await,
                "W1 started within the stop cap"
            );
            assert!(
                request.t0.elapsed() <= SIGNAL_BOUND,
                "W1 started too late in the backoff"
            );
        })
        .await;
    assert_eq!(exit?, SupervisorExit::Stopped);
    assert!(!booted_after(home.path(), 1));
    Ok(())
}

#[tokio::test]
async fn signal_during_backoff_takes_the_ordered_stop_within_half_a_second() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut supervisor = stop_supervisor(home.path(), &crash_script());
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(backoff_entered(&mut status).await);
            let t0 = Instant::now();
            life.signal();
            assert!(
                wait_until(SIGNAL_BOUND, || control.exit_intent().borrow().is_some()).await,
                "the shutdown watch committed a markerless ordered stop during the backoff"
            );
            assert!(t0.elapsed() <= SIGNAL_BOUND);
        })
        .await;
    assert_eq!(exit?, SupervisorExit::Stopped);
    assert_eq!(marker_files(home.path()), [None, None]);
    Ok(())
}

#[tokio::test]
async fn stop_during_spawn_sigterms_when_spawn_ends_and_caps_worker_deadline() -> anyhow::Result<()>
{
    let home = tempfile::tempdir()?;
    let path = home.path();
    let (hold, held) = watch::channel(true);
    let parked = Arc::new(tokio::sync::Notify::new());
    let lines = logs();
    let mut supervisor = stop_supervisor(
        path,
        &json!({"on_sigterm": "ignore", "linger_after_eof": true, "record_frames": true}),
    );
    supervisor.spawn_hold = Some(ExitReadHold {
        held,
        parked: parked.clone(),
    });
    let control = supervisor.stop_control();
    let mut drain = supervisor.last_drain.subscribe();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(
                timeout(SPAWN_WAIT, parked.notified()).await.is_ok(),
                "the spawn is held"
            );
            assert!(
                life.wait(SPAWN_WAIT, || path.join("fixture-booted").exists())
                    .await,
                "the fixture installed its signal handling before releasing the spawn"
            );
            let request = commit(&control, http_stop());
            // test-quality: allow SLEEP_IN_TEST -- Hold the scripted spawn for the ruled eight seconds.
            tokio::time::sleep_until(request.t0 + Duration::from_secs(8)).await;
            assert!(
                sigterm_ms(path, 1).is_none(),
                "SIGTERM waits for spawn to return"
            );
            let release = wall_ms();
            hold.send_replace(false);
            signal_time(path, release).await;
            let written_at = lines.phase_at("stop phase marker_written").expect("W1 ran");
            assert!(written_at >= (request.t0 + Duration::from_secs(8)).into_std());
            assert_eq!(
                drain_report(&mut drain).await.status.signal(),
                Some(libc::SIGKILL)
            );
            let terminated = lines
                .phase_at("stop phase worker_terminated")
                .expect("W2 ended");
            let elapsed = terminated.duration_since(request.t0.into_std());
            assert!(
                (Duration::from_millis(28_400)..=Duration::from_secs(29)).contains(&elapsed),
                "the late SIGTERM is capped at t0 + 28.5 s; actual W2 ended at {elapsed:?}"
            );
            assert!(
                !records(path)
                    .iter()
                    .any(|entry| entry["spawn"] == 1 && entry["kind"] == "worker_frame"),
                "the queued stop prevented startup frames on the late child"
            );
        })
        .await;
    assert_eq!(exit?, SupervisorExit::Stopped);
    Ok(())
}
