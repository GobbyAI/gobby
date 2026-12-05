//! A Retire for the attached generation runs through the one stop reservation (P9.3, P11.1,
//! P12.1): SIGTERM at once and the kill at the worker deadline, an HTTP stop answered busy while
//! the Retire drains, a stop reserved first that ends the worker through its own driver, and a
//! CLI marker that lands before or after the Retire's SIGTERM.

use super::*;
use crate::lifecycle::stop::control::BeginError;
use crate::lifecycle::worker_exchange::Retire;

/// The line the Retire arm logs when a stop already holds the reservation.
const DEFERRED: &str = "retire deferred: a stop holds the reservation";

/// The warn line for a marker the worker could not have read at the Retire's SIGTERM.
const LATE_MARKER: &str =
    "marker arrived after the retire's SIGTERM; the worker shut down without it";

/// A worker that ignores SIGTERM and outlives its link, so only the deadline's kill ends it.
fn ignoring_script() -> Value {
    json!({
        "periodic_groups": [FREE_A, FREE_B],
        "on_sigterm": "ignore",
        "linger_after_eof": true,
    })
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).expect("the bound fits")
}

/// Sends the Retire generation 1's exchange would send.
fn retire_first(retire: &tokio::sync::mpsc::UnboundedSender<Retire>) {
    retire
        .send(Retire { generation: 1 })
        .expect("the supervise loop holds the Retire receiver");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retired_attachment_child_is_sigtermed_at_once_and_killed_at_deadline() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let wait = Duration::from_secs(2);
    let mut supervisor = stop_supervisor(&home, &ignoring_script()).with_worker_wait(wait);
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (sent, sent_ms, respawned)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let sent = std::time::Instant::now();
            let sent_ms = wall_ms();
            retire_first(&retire);
            (sent, sent_ms, respawned(&life, &ops, &home).await)
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    let term = sigterm_ms(&home, 1).map(|ms| ms.saturating_sub(sent_ms));
    let bound = millis(budget::SIGNAL_DISPATCH + HANDLER_SLACK);
    assert!(
        term.is_some_and(|term| term <= bound),
        "the Retire's SIGTERM reached the worker at once: {term:?} ms"
    );
    let killed = lines
        .phase_at("stop phase worker_terminated")
        .and_then(|at| at.checked_duration_since(sent));
    assert!(
        killed.is_some_and(|killed| (wait..=wait + budget::KILL_REAP).contains(&killed)),
        "the TERM-ignoring worker was killed at SIGTERM plus the worker wait: {killed:?}"
    );
    assert!(respawned, "the crash path respawned the worker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_wins_then_http_stop_is_busy() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let mut supervisor =
        stop_supervisor(&home, &ignoring_script()).with_worker_wait(Duration::from_secs(2));
    let control = supervisor.stop_control();
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (termed, during, respawned, after)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            retire_first(&retire);
            let termed = life
                .wait(ADMIT_WAIT, || sigterm_of(&home, 1).is_some())
                .await;
            // A reservation won here is dropped at once, so it releases and writes nothing.
            let during = control.begin(Instant::now()).err();
            let respawned = respawned(&life, &ops, &home).await;
            let after = control.begin(Instant::now()).err();
            (termed, during, respawned, after)
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert!(termed, "the Retire's SIGTERM reached the worker");
    assert_eq!(
        during,
        Some(BeginError::StopBusy),
        "an HTTP stop during the Retire's drain is busy, so no 200 answers for a signalled worker"
    );
    assert!(respawned, "the Retire's crash path respawned the worker");
    assert_eq!(
        after, None,
        "the Retire released the reservation after the reap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_wins_then_retire_defers_to_its_driver() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = stop_supervisor(&home, &script);
    let control = supervisor.stop_control();
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (deferred, untouched, committed)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let pid = boot_pid(&home, 1).expect("spawn 1 recorded its pid");
            let reservation = control
                .begin(Instant::now())
                .expect("an idle supervisor's control reserves the stop");
            retire_first(&retire);
            let deferred = wait_until(ADMIT_WAIT, || {
                lines
                    .daemon(tracing::Level::INFO)
                    .iter()
                    .any(|line| line.message == DEFERRED)
            })
            .await;
            let untouched = sigterm_of(&home, 1).is_none() && alive(pid);
            let committed = reservation.hand_off(http_stop()).is_ok();
            life.wait(DRAIN_BOUND, || false).await;
            (deferred, untouched, committed)
        })
        .await;
    assert!(
        deferred,
        "the Retire found the stop's reservation and waited"
    );
    assert!(
        untouched,
        "the waiting Retire sent no SIGTERM and left the worker alive"
    );
    assert!(committed, "the reserved stop committed to the supervisor");
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "the stop's driver ended the worker and the supervisor: {exit:?}"
    );
    assert_eq!(
        sigterms(&home)
            .iter()
            .map(|record| record["marker"]["source"].clone())
            .collect::<Vec<_>>(),
        [json!("http_shutdown")],
        "one SIGTERM, the stop's own, with its marker already on disk"
    );
    assert!(!booted_after(&home, 1), "the stop spawned nothing");
}

/// A CLI restart with terminals, as `gobby restart --terminals` writes it.
fn cli_restart(home: &Path) {
    python_write(
        home,
        "cli_restart",
        "restart",
        &json!({ "drain_terminals": true }),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_before_retire_sigterm_is_seen_by_the_worker() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    // The worker exits 1.5 s after SIGTERM, so the signal below lands inside the drain.
    let script = json!({
        "periodic_groups": [FREE_A, FREE_B],
        "on_sigterm": { "exit_after_ms": 1500 },
    });
    let mut supervisor = stop_supervisor(&home, &script);
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (termed, alive_at_signal)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let pid = boot_pid(&home, 1).expect("spawn 1 recorded its pid");
            cli_restart(&home);
            retire_first(&retire);
            let termed = life
                .wait(ADMIT_WAIT, || sigterm_of(&home, 1).is_some())
                .await;
            let alive_at_signal = alive(pid);
            life.signal();
            life.wait(DRAIN_BOUND, || false).await;
            (termed, alive_at_signal)
        })
        .await;
    assert!(termed, "the Retire's SIGTERM reached the worker");
    assert!(
        alive_at_signal,
        "the worker was still draining when gdaemon was signalled"
    );
    let marker = sigterm_of(&home, 1).map(|record| record["marker"].clone());
    assert_eq!(
        marker
            .as_ref()
            .map(|marker| (marker["source"].clone(), marker["drain_terminals"].clone())),
        Some((json!("cli_restart"), json!(true))),
        "Python's reader saw the CLI's marker at the Retire's SIGTERM: {marker:?}"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::StopTerminals),
        "W5 follows the marker as a signal stop does (J13a): {exit:?}"
    );
    assert_eq!(
        lines.warned(LATE_MARKER),
        Vec::<String>::new(),
        "a marker in place before SIGTERM is not late"
    );
    assert!(
        !booted_after(&home, 1),
        "the signalled supervisor spawned nothing"
    );
}

/// The marker W5 applies is the one the late-marker check judges: a marker that lands after the
/// reap, while the exit read is held, still gets its warn line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_written_at_the_exit_read_is_the_one_warned_about() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let (held, receiver) = watch::channel(true);
    let parked = Arc::new(tokio::sync::Notify::new());
    let mut supervisor = stop_supervisor(&home, &json!({ "periodic_groups": [FREE_A, FREE_B] }));
    supervisor.hold_exit_reads(crate::lifecycle::shutdown_intent::ExitReadHold {
        held: receiver,
        parked: Arc::clone(&parked),
    });
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, read_parked) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let parked_read = parked.notified();
            tokio::pin!(parked_read);
            parked_read.as_mut().enable();
            retire_first(&retire);
            let read_parked = tokio::time::timeout(DRAIN_BOUND, parked_read).await.is_ok();
            // The reap is done and W5's read is held: this marker is the one W5 consumes. It is
            // stamped just after the worker's SIGTERM, before the exit path's own clock reading.
            let termed = sigterm_ms(&home, 1).expect("the Retire's SIGTERM was recorded");
            let record = json!({
                "source": "cli_restart",
                "intent": "restart",
                "timestamp": termed as f64 / 1000.0 + 0.001,
                "details": { "drain_terminals": true },
            });
            std::fs::write(
                home.join(ACTIVE),
                serde_json::to_vec(&record).expect("the record encodes"),
            )
            .expect("the CLI's marker is written");
            held.send_replace(false);
            life.wait(DRAIN_BOUND, || false).await;
            read_parked
        })
        .await;
    assert!(read_parked, "the Retire's exit read reached the hold");
    assert_eq!(
        sigterm_of(&home, 1).map(|record| record["marker"]["source"].clone()),
        Some(json!("external_sigterm")),
        "Python's reader found no marker at the Retire's SIGTERM"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::RestartTerminals),
        "W5 applied the marker written at its read: {exit:?}"
    );
    let warned = lines.warned(LATE_MARKER);
    assert!(
        warned.len() == 1 && warned[0].contains("cli_restart"),
        "the marker W5 applied got the one warn line: {warned:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_after_retire_sigterm_is_unseen_by_the_worker() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    // The worker outlives SIGTERM until the deadline's kill, long enough for the CLI's write.
    let mut supervisor =
        stop_supervisor(&home, &ignoring_script()).with_worker_wait(Duration::from_secs(8));
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (termed, alive_at_write)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            let pid = boot_pid(&home, 1).expect("spawn 1 recorded its pid");
            retire_first(&retire);
            let termed = life
                .wait(ADMIT_WAIT, || sigterm_of(&home, 1).is_some())
                .await;
            cli_restart(&home);
            let alive_at_write = alive(pid);
            life.signal();
            life.wait(DRAIN_BOUND, || false).await;
            (termed, alive_at_write)
        })
        .await;
    assert!(termed, "the Retire's SIGTERM reached the worker");
    assert!(
        alive_at_write,
        "the worker was still draining when the CLI wrote its marker"
    );
    assert_eq!(
        sigterm_of(&home, 1).map(|record| record["marker"]["source"].clone()),
        Some(json!("external_sigterm")),
        "Python's reader found no marker at the Retire's SIGTERM"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::StopTerminals),
        "W5 applies the late marker as today's exit read does (J8 option A): {exit:?}"
    );
    let warned = lines.warned(LATE_MARKER);
    assert!(
        warned.len() == 1 && warned[0].contains("cli_restart"),
        "one warn line names the late marker's source: {warned:?}"
    );
    assert!(
        !booted_after(&home, 1),
        "the signalled supervisor spawned nothing"
    );
}
