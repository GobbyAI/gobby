//! Deadline and stop ordering while readiness still owns its exchange.

use axum::Router;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::route_family::RouteFamily;
use tokio::sync::Notify;

use super::*;
use crate::front_door::FrontDoorState;
use crate::lifecycle::backend::{BackendChild, handshake::StartNext, monitor::Pulse};
use crate::lifecycle::shutdown_intent::IntentMarker;
use crate::startup::progress::shared;

#[derive(Clone, Copy, PartialEq, Eq)]
enum EndStart {
    Deadline,
    Signal,
    DeadlineAndCommittedStop,
}

async fn start_ends(
    fault: RecoveryFault,
    trigger: EndStart,
    ignores_sigterm: bool,
) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path();
    let mut script = fault.script();
    if !ignores_sigterm {
        script["by_spawn"]["1"]["on_sigterm"] = json!("exit");
    }
    let (expire, deadline) = tokio::sync::oneshot::channel();
    let mut supervisor = stop_supervisor(path, &script).with_test_readiness_deadline(deadline);
    let mut status = supervisor.subscribe();
    let mut drain = supervisor.last_drain.subscribe();
    let ops = supervisor.worker_ops();
    let stop = supervisor.stop_control();
    let life = Lifetime::new();
    let lines = logs();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(
                life.wait(SPAWN_WAIT, || records(path).iter().any(|entry| {
                    entry["spawn"] == 1 && entry["kind"] == "recovery_fault"
                }))
                .await,
                "readiness is waiting on generation 1's recovery frame"
            );
            let started = std::time::Instant::now();
            let trigger_ms = match trigger {
                EndStart::Signal => {
                    let now = wall_ms();
                    life.signal();
                    now
                }
                EndStart::Deadline => {
                    let now = wall_ms();
                    expire.send(Instant::now()).expect("the pending deadline");
                    now
                }
                EndStart::DeadlineAndCommittedStop => {
                    // Both inputs are ready at the supervisor's next poll in this task.
                    expire.send(Instant::now()).expect("the pending deadline");
                    commit(&stop, http_stop()).ms
                }
            };
            let signal_ms = signal_time(path, trigger_ms).await;
            let outcome = drain_report(&mut drain).await;
            assert_eq!(outcome.in_flight, FlightDisposition::Moved);
            if ignores_sigterm {
                assert_eq!(outcome.status.signal(), Some(libc::SIGKILL));
                assert_worker_deadline(&lines, trigger_ms, signal_ms);
            } else {
                assert!(outcome.status.success(), "the worker exited on SIGTERM");
            }
            let ordered_stop = lines
                .phases_since(started)
                .iter()
                .any(|phase| phase == "stop phase admission_closed");
            assert_eq!(ordered_stop, trigger != EndStart::Deadline);
            if trigger == EndStart::Deadline {
                assert!(
                    backoff_entered(&mut status).await,
                    "deadline uses crash backoff"
                );
                assert!(
                    respawned(&life, &ops, path).await,
                    "the successor reaches Ready"
                );
                let reply = ops
                    .invoke(
                        "recovery.sandbox_reaping",
                        json!({}),
                        Instant::now() + Duration::from_secs(5),
                    )
                    .await;
                assert_eq!(reply, Ok(json!(0)), "generation 2 serves on its link");
            } else {
                assert!(ops.current().is_none(), "the stopped worker never attached");
            }
        })
        .await;
    assert_eq!(exit?, SupervisorExit::Stopped);
    assert!(
        !records(path)
            .iter()
            .any(|entry| entry["spawn"] == 1 && entry["kind"] == "after_recovery_fault"),
        "no subsequent frame reached the retired attachment"
    );
    Ok(())
}

#[tokio::test]
async fn never_ready_worker_drained_and_respawned() -> anyhow::Result<()> {
    start_ends(RecoveryFault::Hang, EndStart::Deadline, false).await
}

#[derive(Default)]
struct ParkAfterReady {
    ready: Notify,
    resume: Notify,
}

impl RouteFamily<FrontDoorState> for ParkAfterReady {
    fn name(&self) -> &'static str {
        "probe_ready_reservation"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn recovery_complete<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            self.ready.notify_one();
            self.resume.notified().await;
            Ok(())
        })
    }
}

fn restart_recovery_pending() -> Value {
    let body: Value = serde_json::from_slice(&shared().body()).expect("the startup progress row");
    body["restart_recovery_pending"].clone()
}

#[tokio::test]
async fn releasing_a_reservation_after_recovery_ready_marks_the_row_pending() -> anyhow::Result<()>
{
    let home = tempfile::tempdir()?;
    let family: &'static ParkAfterReady = Box::leak(Box::new(ParkAfterReady::default()));
    let driver = Arc::new(RecoveryDriver::new(
        RECOVERY_ORDER,
        Vec::new(),
        vec![ActivationEntry {
            family,
            backend: RouteBackend::Native,
        }],
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        BIND_MS,
    ));
    let supervisor = stop_supervisor(home.path(), &json!({})).with_recovery(driver.clone());
    // The lease work that would record its registry never starts here, so the readiness slot
    // reads the built step registry this test keeps alive.
    let registry = Arc::new(crate::periodic::Registry::new(
        crate::periodic::steps::groups(),
    ));
    driver.monitor_readiness.set_registry(&registry);
    let stop = supervisor.stop_control();
    let lines = logs();
    let (_signal, mut shutdown) = watch::channel(false);
    let mut pulse = Pulse::new(&supervisor);
    let mut requests = supervisor.stop_requests.try_lock()?;
    let mut markers = IntentMarker::new(home.path());
    driver.begin_round(&**shared());
    driver.run_pre_spawn().await.expect("the pre-spawn order");
    let mut child = BackendChild::spawn_fenced(
        &supervisor.config,
        supervisor.spawn_generations(),
        supervisor.spawn_epoch(),
    )
    .await?;
    driver.note_spawned();
    let attachment = child.worker.take().expect("the Rust worker link");

    // Drive one attempt directly so the next begin_round cannot hide a stale Ready row.
    let run = supervisor.supervise_handshake(
        &mut child,
        attachment,
        &mut shutdown,
        &mut pulse,
        &mut requests,
        &mut markers,
    );
    let reserve = async {
        timeout(SPAWN_WAIT, family.ready.notified())
            .await
            .expect("the readiness slot updated the row");
        assert_eq!(restart_recovery_pending(), json!(false));
        let reservation = stop.begin(Instant::now()).expect("reserve the stop");
        family.resume.notify_one();
        assert!(
            wait_until(SPAWN_WAIT, || lines
                .phase_at("worker start aborted by the generation fence")
                .is_some())
            .await,
            "the final recovery fence refused the ready worker"
        );
        drop(reservation);
    };
    let (result, ()) = tokio::join!(run, reserve);
    assert!(matches!(result?, StartNext::Aborted));
    assert!(
        child.child.try_wait()?.is_some(),
        "the refused worker was reaped"
    );
    assert_eq!(
        restart_recovery_pending(),
        json!(true),
        "the released reservation must not leave the reaped worker's readiness published"
    );
    Ok(())
}

#[tokio::test]
async fn stop_during_readiness_starts_within_half_a_second() -> anyhow::Result<()> {
    start_ends(RecoveryFault::Hang, EndStart::Signal, false).await
}

#[tokio::test]
async fn permanent_recovery_hang_at_readiness_timeout() -> anyhow::Result<()> {
    start_ends(RecoveryFault::Hang, EndStart::Deadline, true).await
}

#[tokio::test]
async fn stalled_partial_frame_at_readiness_timeout() -> anyhow::Result<()> {
    start_ends(RecoveryFault::PartialFrame, EndStart::Deadline, true).await
}

#[tokio::test]
async fn stop_at_the_readiness_deadline_boundary_wins_and_the_timeout_cuts_over_otherwise()
-> anyhow::Result<()> {
    start_ends(
        RecoveryFault::Hang,
        EndStart::DeadlineAndCommittedStop,
        false,
    )
    .await?;
    start_ends(RecoveryFault::Hang, EndStart::Deadline, false).await
}
