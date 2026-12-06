//! W1's marker: what Python's reader sees at SIGTERM, the write's bound, a failed, late or
//! stalled writer, a CLI that replaces the marker during the stop, and W5 following the
//! committed request rather than the file.

use super::*;

/// One HTTP stop's marker case: the committed request and what Python's reader must return at
/// SIGTERM.
struct MarkerCase {
    name: &'static str,
    request: StopRequest,
    intent: &'static str,
    drain_terminals: bool,
    restart_scope: Value,
}

fn marker_cases() -> Vec<MarkerCase> {
    vec![
        MarkerCase {
            name: "restart",
            request: http_restart(false),
            intent: "restart",
            drain_terminals: false,
            restart_scope: Value::Null,
        },
        MarkerCase {
            name: "restart with terminals",
            request: http_restart(true),
            intent: "restart",
            drain_terminals: true,
            restart_scope: Value::Null,
        },
        MarkerCase {
            name: "stop",
            request: http_stop(),
            intent: "stop",
            drain_terminals: false,
            restart_scope: Value::Null,
        },
        MarkerCase {
            name: "stop with terminals",
            request: http_request(
                StopIntent::Stop,
                true,
                "http_shutdown",
                MarkerIntent::Stop,
                json!({ "drain_terminals": true }),
            ),
            intent: "stop",
            drain_terminals: true,
            restart_scope: Value::Null,
        },
        MarkerCase {
            name: "supervisor-scope restart",
            request: http_request(
                StopIntent::Stop,
                false,
                "http_shutdown",
                MarkerIntent::Restart,
                json!({ "restart_scope": "supervisor" }),
            ),
            intent: "restart",
            drain_terminals: false,
            restart_scope: json!("supervisor"),
        },
    ]
}

/// The marker fields a case checks, as Python's reader returned them at SIGTERM.
fn marker_reading(name: &str, marker: &Value) -> Value {
    json!({
        "case": name,
        "source": marker["source"],
        "intent": marker["intent"],
        "stale": marker["stale"],
        "error": marker["error"],
        "drain_terminals": marker["drain_terminals"],
        "restart_scope": marker["restart_scope"],
    })
}

/// What one committed stop showed.
struct StopRun {
    exit: anyhow::Result<SupervisorExit>,
    committed: Committed,
    /// Spawn 1's SIGTERM record.
    sigterm: Option<Value>,
    /// Whether generation 2 attached after a restart.
    respawned: bool,
    /// Both marker files once the stop ended (a stop) or generation 2 attached (a restart).
    after: [Option<Vec<u8>>; 2],
}

impl StopRun {
    /// Python's reader at spawn 1's SIGTERM, as (source, intent, drain_terminals).
    fn read_at_sigterm(&self) -> (Value, Value, Value) {
        let marker = self
            .sigterm
            .as_ref()
            .map(|record| record["marker"].clone())
            .unwrap_or_default();
        (
            marker["source"].clone(),
            marker["intent"].clone(),
            marker["drain_terminals"].clone(),
        )
    }

    /// How long after the commit spawn 1's SIGTERM reached the worker.
    fn sigterm_after_commit(&self) -> Option<u64> {
        self.sigterm
            .as_ref()
            .and_then(|record| record["ms"].as_u64())
            .map(|ms| ms.saturating_sub(self.committed.ms))
    }
}

/// Runs one stop over a fresh home: generation 1 attaches, `request` commits, and the run ends
/// at the stop's exit or at generation 2's attach.
async fn run_stop(
    home: &Path,
    script: &Value,
    publish: Option<Arc<TestPublish>>,
    request: StopRequest,
) -> StopRun {
    let mut supervisor = stop_supervisor(home, script);
    if let Some(publish) = publish {
        supervisor = supervisor.with_marker_publish(publish);
    }
    let restart = request.intent == StopIntent::Restart;
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (committed, respawned, after)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            let committed = commit(&control, request);
            life.wait(SPAWN_WAIT, || sigterm_of(home, 1).is_some())
                .await;
            let respawned = if restart {
                respawned(&life, &ops, home).await
            } else {
                life.wait(DRAIN_BOUND, || false).await
            };
            (committed, respawned, marker_files(home))
        })
        .await;
    StopRun {
        exit,
        committed,
        sigterm: sigterm_of(home, 1),
        respawned,
        after,
    }
}

fn free_script() -> Value {
    json!({ "periodic_groups": [FREE_A, FREE_B] })
}

fn json_of(bytes: Option<&Vec<u8>>) -> Value {
    bytes
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_on_disk_before_sigterm_with_intent_and_drain_terminals() {
    // Every case runs before any assertion, so each one's reading is in the evidence.
    let mut expected = Vec::new();
    let mut seen = Vec::new();
    for case in marker_cases() {
        let tempdir = tempfile::tempdir().expect("a temporary home");
        expected.push(json!({
            "case": case.name,
            "source": case.request.source,
            "intent": case.intent,
            "stale": false,
            "error": null,
            "drain_terminals": case.drain_terminals,
            "restart_scope": case.restart_scope,
        }));
        let run = run_stop(tempdir.path(), &free_script(), None, case.request.clone()).await;
        let reading = match &run.sigterm {
            Some(record) => marker_reading(case.name, &record["marker"]),
            None => json!({ "case": case.name, "sigterm": "none recorded" }),
        };
        seen.push(json!({ "exit": format!("{:?}", run.exit), "reading": reading }));
    }
    let readings: Vec<Value> = seen.iter().map(|run| run["reading"].clone()).collect();
    assert_eq!(
        readings, expected,
        "Python's reader sees each stop's marker at SIGTERM; runs: {seen:#?}"
    );
    assert!(
        seen.iter().all(|run| run["exit"]
            .as_str()
            .is_some_and(|exit| exit.starts_with("Ok("))),
        "every lifetime ends cleanly: {seen:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driver_writes_the_marker_once_and_never_unlinks() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let publish = TestPublish::new(Write::Real);
    let run = run_stop(
        tempdir.path(),
        &free_script(),
        Some(Arc::clone(&publish)),
        http_restart(false),
    )
    .await;
    assert!(
        run.exit.is_ok(),
        "the lifetime ends cleanly: {:?}",
        run.exit
    );
    assert!(run.respawned, "the committed restart respawned the worker");
    assert_eq!(publish.calls(), 1, "W1 wrote the marker exactly once");
    // W5 keeps both files; generation 2's bind then removes only the active one.
    assert_eq!(
        run.after
            .iter()
            .map(|file| json_of(file.as_ref())["source"].clone())
            .collect::<Vec<_>>(),
        [Value::Null, json!("http_restart")],
        "after generation 2 is admitted, only the source record of the restart is on disk"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_marker_write_hits_its_bound_and_sigterm_still_goes_out() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let publish = TestPublish::new(Write::Delay(Duration::from_millis(600)));
    let run = run_stop(
        tempdir.path(),
        &free_script(),
        Some(Arc::clone(&publish)),
        http_restart(false),
    )
    .await;
    let bound =
        u64::try_from((budget::MARKER_IO + budget::SIGNAL_DISPATCH + HANDLER_SLACK).as_millis())
            .expect("the bound fits");
    assert!(
        run.exit.is_ok(),
        "the lifetime ends cleanly: {:?}",
        run.exit
    );
    assert!(
        run.sigterm_after_commit()
            .is_some_and(|after| after <= bound),
        "SIGTERM reached the worker by t0 + 0.5 s: {:?} ms",
        run.sigterm_after_commit()
    );
    assert_eq!(
        lines.warned("stop marker not written").len(),
        1,
        "the bounded write logs one warn line"
    );
    assert_eq!(
        run.read_at_sigterm(),
        (json!("external_sigterm"), json!("stop"), json!(false)),
        "Python's reader saw no restart intent, so no HOLD"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_close_to_its_deadline_still_sigterms_by_half_a_second() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    // 40 ms under the bound, which leaves the commit's hand-off to the writer its time.
    let publish = TestPublish::new(Write::Takes(Duration::from_millis(360)));
    let run = run_stop(
        tempdir.path(),
        &free_script(),
        Some(Arc::clone(&publish)),
        http_restart(false),
    )
    .await;
    let bound =
        u64::try_from((budget::MARKER_IO + budget::SIGNAL_DISPATCH + HANDLER_SLACK).as_millis())
            .expect("the bound fits");
    assert!(
        run.exit.is_ok(),
        "the lifetime ends cleanly: {:?}",
        run.exit
    );
    assert_eq!(
        run.read_at_sigterm(),
        (json!("http_restart"), json!("restart"), json!(false)),
        "the marker was on disk when SIGTERM reached the worker"
    );
    assert!(
        run.sigterm_after_commit()
            .is_some_and(|after| (360..=bound).contains(&after)),
        "SIGTERM followed the 0.36 s write and came by t0 + 0.5 s: {:?} ms",
        run.sigterm_after_commit()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_marker_write_logs_and_stops_without_hold() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let publish = TestPublish::new(Write::Fail);
    let run = run_stop(
        tempdir.path(),
        &free_script(),
        Some(Arc::clone(&publish)),
        http_restart(false),
    )
    .await;
    assert!(
        run.exit.is_ok(),
        "the lifetime ends cleanly: {:?}",
        run.exit
    );
    assert!(
        run.sigterm.is_some(),
        "SIGTERM went out after the failed write"
    );
    assert_eq!(
        run.read_at_sigterm(),
        (json!("external_sigterm"), json!("stop"), json!(false)),
        "Python's reader saw no restart intent, so no HOLD"
    );
    assert_eq!(
        lines.warned("stop marker not written").len(),
        1,
        "the failed write logs one warn line"
    );
    assert!(
        run.respawned,
        "W5 still respawned from the committed restart"
    );
}

/// What a writer released after its stop ended showed.
struct LateWrite {
    entered: bool,
    outcomes: Vec<Result<Published, String>>,
    unchanged: bool,
    temps: Vec<String>,
}

/// Releases `publish` and waits for its outcome, then compares the marker files to `before`.
async fn release_late_writer(
    home: &Path,
    publish: &TestPublish,
    before: &[Option<Vec<u8>>; 2],
) -> LateWrite {
    let entered = publish.entered();
    publish.release();
    wait_until(ADMIT_WAIT, || !publish.outcomes().is_empty()).await;
    LateWrite {
        entered,
        outcomes: publish.outcomes(),
        unchanged: marker_files(home) == *before,
        temps: temps(home),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_write_across_generation_change_publishes_nothing() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(Write::GateFirst);
    let mut supervisor =
        stop_supervisor(&home, &free_script()).with_marker_publish(publish.clone());
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (respawned, late, second)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            commit(&control, http_restart(false));
            let respawned = respawned(&life, &ops, &home).await;
            let before = marker_files(&home);
            let late = release_late_writer(&home, &publish, &before).await;
            // The new generation's own restart writes and reads its own marker.
            let second = if respawned {
                commit(&control, http_restart(false));
                life.wait(SPAWN_WAIT, || sigterm_of(&home, 2).is_some())
                    .await;
                sigterm_of(&home, 2).map(|record| record["marker"]["source"].clone())
            } else {
                None
            };
            (respawned, late, second)
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert_eq!(
        sigterm_of(&home, 1).map(|record| record["marker"]["source"].clone()),
        Some(json!("external_sigterm")),
        "the blocked writer published nothing before generation 1's SIGTERM"
    );
    assert!(respawned, "W5 respawned from the committed restart");
    assert!(late.entered, "the first write was held before staging");
    assert_eq!(
        late.outcomes,
        [Ok(Published::SlotClosed)],
        "the released writer found the slot closed"
    );
    assert!(
        late.unchanged,
        "both marker paths are as they were after W5"
    );
    assert!(
        late.temps.is_empty(),
        "no staged temp remains: {:?}",
        late.temps
    );
    assert_eq!(
        second,
        Some(json!("http_restart")),
        "the second restart's own marker reached generation 2's SIGTERM"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_past_deadline_finds_slot_closed() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(Write::GateFirst);
    let run = run_stop(
        &home,
        &free_script(),
        Some(Arc::clone(&publish)),
        http_stop(),
    )
    .await;
    let late = release_late_writer(&home, &publish, &run.after).await;
    assert_eq!(
        run.exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "the plain stop stops: {:?}",
        run.exit
    );
    assert_eq!(
        run.read_at_sigterm().0,
        json!("external_sigterm"),
        "nothing was published before SIGTERM"
    );
    assert!(late.entered, "the write was held before staging");
    assert_eq!(
        late.outcomes,
        [Ok(Published::SlotClosed)],
        "the writer released past its deadline found the slot closed"
    );
    assert!(
        late.unchanged,
        "nothing was published after marker_deadline"
    );
    assert!(
        late.temps.is_empty(),
        "no staged temp remains: {:?}",
        late.temps
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_sigterm_still_closes_the_slot_on_a_late_writer() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(Write::GateFirst);
    let mut supervisor = stop_supervisor(&home, &free_script())
        .with_marker_publish(publish.clone())
        .with_failing_sigterm(libc::EPERM);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (ended, after)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            commit(&control, http_stop());
            let ended = wait_until(DRAIN_BOUND, || life.exited()).await;
            (ended, marker_files(&home))
        })
        .await;
    let late = release_late_writer(&home, &publish, &after).await;
    assert!(ended, "the failed SIGTERM ended the lifetime");
    assert!(
        exit.is_err(),
        "the SIGTERM failure is the lifetime's error: {exit:?}"
    );
    assert!(
        sigterm_of(&home, 1).is_none(),
        "no SIGTERM reached the worker"
    );
    assert!(late.entered, "the write was held before staging");
    assert_eq!(
        late.outcomes,
        [Ok(Published::SlotClosed)],
        "the writer released after the failed stop found the slot closed"
    );
    assert!(late.unchanged, "nothing was published after the stop ended");
    assert!(
        late.temps.is_empty(),
        "no staged temp remains: {:?}",
        late.temps
    );
}

/// The slot close runs on no blocking pool, so however late one would schedule it the slot is
/// closed when the failed stop ends: with no writer inside its renames, nothing is pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slot_closes_on_a_failed_sigterm_however_late_the_blocking_pool_runs() {
    let lines = logs();
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(Write::GateFirst);
    let mut supervisor = stop_supervisor(&home, &free_script())
        .with_marker_publish(publish.clone())
        .with_failing_sigterm(libc::EPERM);
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (ended, after)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            commit(&control, http_stop());
            let ended = wait_until(DRAIN_BOUND, || life.exited()).await;
            (ended, marker_files(&home))
        })
        .await;
    // Released after the stop ended, so only a close that already ran stops it.
    let late = release_late_writer(&home, &publish, &after).await;
    assert!(ended, "the failed SIGTERM ended the lifetime");
    assert!(
        exit.is_err(),
        "the SIGTERM failure is the lifetime's error: {exit:?}"
    );
    assert!(late.entered, "the write was held before staging");
    assert_eq!(
        late.outcomes,
        [Ok(Published::SlotClosed)],
        "the writer released after the failed stop found the slot closed"
    );
    assert!(late.unchanged, "nothing was published after the stop ended");
    assert!(
        late.temps.is_empty(),
        "no staged temp remains: {:?}",
        late.temps
    );
    assert_eq!(
        lines.warned("stop marker pending"),
        Vec::<String>::new(),
        "a free lock closes at once, so the close never reports a stall"
    );
}

/// A stale holder of the publish lock, such as an earlier stop's writer inside its renames,
/// must not delay this stop's close: once the failed stop ends, its own late writer finds the
/// slot closed, however late the lock frees.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contended_slot_closes_on_a_failed_sigterm_before_the_lock_frees() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(Write::GateFirst);
    let mut supervisor = stop_supervisor(&home, &free_script())
        .with_marker_publish(publish.clone())
        .with_failing_sigterm(libc::EPERM);
    let control = supervisor.stop_control();
    let slot = Arc::clone(control.marker_slot());
    let ops = supervisor.worker_ops();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (free_tx, free_rx) = std::sync::mpsc::channel::<()>();
    let life = Lifetime::new();
    let (exit, (held, ended, after)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            commit(&control, http_stop());
            // The writer is gated before staging, so the slot is open for this stop. The stale
            // holder takes the lock now, before the close, and keeps it past the stop's end.
            let gated = wait_until(DRAIN_BOUND, || publish.entered()).await;
            let holder = Arc::clone(&slot);
            std::thread::spawn(move || {
                let _guard = holder.hold();
                let _ = held_tx.send(());
                let _ = free_rx.recv();
            });
            let held = gated && held_rx.recv_timeout(DRAIN_BOUND).is_ok();
            let ended = wait_until(DRAIN_BOUND, || life.exited()).await;
            (held, ended, marker_files(&home))
        })
        .await;
    // The lock frees, then the writer runs: only the close's revocation stops it.
    let _ = free_tx.send(());
    let late = release_late_writer(&home, &publish, &after).await;
    assert!(held, "the stale holder took the lock after the slot opened");
    assert!(ended, "the failed SIGTERM ended the lifetime");
    assert!(
        exit.is_err(),
        "the SIGTERM failure is the lifetime's error: {exit:?}"
    );
    assert!(late.entered, "the write was held before staging");
    assert_eq!(
        late.outcomes,
        [Ok(Published::SlotClosed)],
        "the writer released after the failed stop found the slot closed"
    );
    assert!(late.unchanged, "nothing was published after the stop ended");
    assert!(
        late.temps.is_empty(),
        "no staged temp remains: {:?}",
        late.temps
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_stalled_in_rename_never_respawns() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(Write::HoldLock);
    let before = marker_files(&home);
    let mut supervisor = stop_supervisor(&home, &free_script())
        .with_marker_publish(publish.clone())
        .with_worker_wait(Duration::from_secs(2));
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, &home).await, "generation 1 attached");
            commit(&control, http_restart(false));
            life.wait(DRAIN_BOUND, || false).await;
        })
        .await;
    let still_blocked = publish.entered() && publish.outcomes().is_empty();
    let after = marker_files(&home);
    let booted = booted_after(&home, 1);
    publish.release();
    assert!(
        still_blocked,
        "the writer held the publish lock through W5 and was still blocked at the return"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "a pending marker stops although the committed intent was a restart: {exit:?}"
    );
    assert!(!booted, "no respawn happened");
    assert_eq!(after, before, "both marker paths are unchanged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_failure_on_terminals_restart_keeps_terminals_and_respawns() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let script = json!({ "periodic_groups": [FREE_A, FREE_B], "descendants": true });
    let publish = TestPublish::new(Write::Fail);
    let run = run_stop(
        &home,
        &script,
        Some(Arc::clone(&publish)),
        http_restart(true),
    )
    .await;
    let terminal_host = descendants(&home, 1).map(|(_, own_session)| own_session);
    let survived = terminal_host.is_some_and(alive);
    for spawn in [1, 2] {
        if let Some((own_group, own_session)) = descendants(&home, spawn) {
            end_process(own_group);
            end_process(own_session);
        }
    }
    assert!(
        run.exit.is_ok(),
        "the lifetime ends cleanly: {:?}",
        run.exit
    );
    assert_eq!(
        run.read_at_sigterm(),
        (json!("external_sigterm"), json!("stop"), json!(false)),
        "Python's reader read no marker"
    );
    assert!(
        survived,
        "the terminal host in its own session survived: {terminal_host:?}"
    );
    assert!(
        run.respawned,
        "W5 respawned from the committed restart and generation 2 published its op client"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_replaced_during_stop_is_last_writer() {
    // Python's writer, run beforehand in another home, so the replacement fits inside W1.
    let scratch = tempfile::tempdir().expect("a scratch home");
    python_write(scratch.path(), "cli_stop", "stop", &json!({}));
    let replacement = std::fs::read(scratch.path().join(ACTIVE)).expect("Python wrote its marker");
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let publish = TestPublish::new(Write::Replace(replacement));
    let run = run_stop(
        tempdir.path(),
        &free_script(),
        Some(Arc::clone(&publish)),
        http_restart(false),
    )
    .await;
    assert!(
        run.exit.is_ok(),
        "the lifetime ends cleanly: {:?}",
        run.exit
    );
    assert_eq!(
        run.read_at_sigterm(),
        (json!("cli_stop"), json!("stop"), json!(false)),
        "Python read the CLI's replacement, the last writer"
    );
    assert!(
        run.respawned,
        "W5's outcome is the committed restart, not the replacement"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w5_takes_the_committed_intent() {
    let restart_home = tempfile::tempdir().expect("a temporary home");
    let restart = run_stop(
        restart_home.path(),
        &free_script(),
        None,
        http_request(
            StopIntent::Restart,
            false,
            "http_restart",
            MarkerIntent::Stop,
            json!({}),
        ),
    )
    .await;
    let stop_home = tempfile::tempdir().expect("a temporary home");
    let stop = run_stop(
        stop_home.path(),
        &free_script(),
        None,
        http_request(
            StopIntent::Stop,
            false,
            "http_shutdown",
            MarkerIntent::Restart,
            json!({}),
        ),
    )
    .await;
    assert!(
        restart.respawned,
        "a committed restart with a stop marker on disk respawns: {:?}",
        restart.exit
    );
    assert_eq!(
        stop.exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "a committed stop with a restart marker on disk stops"
    );
    assert!(
        !booted_after(stop_home.path(), 1),
        "the committed stop spawned nothing after generation 1"
    );
}

/// Whether a replacement on the same home takes the machine claim now: the service launch's
/// conversion, which checks the flock but not the owner's pid.
fn replacement_claims(home: &Path) -> bool {
    crate::lifecycle::pid_file::convert_or_acquire_service_claim(&home.join("gobby.pid"), None)
        .is_ok()
}

/// After a stalled writer ends the lifetime, a replacement process on the same home cannot take
/// the machine claim while that writer is inside its renames. Its claim frees once the writer
/// finishes, so the claim is not leaked.
async fn stalled_writer_keeps_the_claim(childless: bool) {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(Write::HoldLock);
    let before = marker_files(&home);
    let mut supervisor = stop_supervisor(&home, &free_script())
        .with_marker_publish(publish.clone())
        .with_worker_wait(Duration::from_secs(2));
    if childless {
        supervisor = supervisor.without_child();
    }
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, ()) = life
        .run(&mut supervisor, async {
            if childless {
                let held = status.wait_for(|status| matches!(status, BackendStatus::Stopped));
                let held = tokio::time::timeout(ADMIT_WAIT, held).await;
                assert!(held.is_ok_and(|seen| seen.is_ok()), "the lifetime holds");
            } else {
                assert!(attached(&ops, &home).await, "generation 1 attached");
            }
            commit(&control, http_restart(false));
            life.wait(DRAIN_BOUND, || life.exited()).await;
        })
        .await;
    let still_blocked = publish.entered() && publish.outcomes().is_empty();
    let refused = !replacement_claims(&home);
    let unchanged = marker_files(&home) == before;
    publish.release();
    let freed = wait_until(ADMIT_WAIT, || replacement_claims(&home)).await;
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "childless {childless}: a pending marker stops: {exit:?}"
    );
    assert!(still_blocked, "childless {childless}: the writer was held");
    assert!(
        refused,
        "childless {childless}: a replacement took the machine claim while the old writer was \
         inside its renames"
    );
    assert!(
        unchanged,
        "childless {childless}: both marker paths are unchanged"
    );
    assert!(
        freed,
        "childless {childless}: the claim frees once the writer finishes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_cannot_claim_while_a_stalled_writer_publishes() {
    stalled_writer_keeps_the_claim(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_replacement_cannot_claim_while_a_stalled_writer_publishes() {
    stalled_writer_keeps_the_claim(true).await;
}

/// The async owner is cut while its writer is admitted: the lifetime future and the supervisor
/// drop, as the teardown cap and runtime shutdown drop them, before any epilogue runs. `write`
/// parks the writer inside its renames (`HoldLock`) or before it stages (`GateFirst`, which then
/// publishes, since no close ran). A replacement on the same home still cannot take the machine
/// claim until the writer leaves, and the claim frees once it does.
async fn cut_owner_keeps_the_claim(childless: bool, write: Write) {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let publish = TestPublish::new(write);
    let mut supervisor = stop_supervisor(&home, &free_script())
        .with_marker_publish(publish.clone())
        .with_worker_wait(Duration::from_secs(2));
    if childless {
        supervisor = supervisor.without_child();
    }
    let control = supervisor.stop_control();
    let ops = supervisor.worker_ops();
    let mut status = supervisor.subscribe();
    let shutdown = watch::channel(false);
    let entered = {
        let lifetime = supervisor.run(shutdown.1);
        let observe = async {
            if childless {
                let held = status.wait_for(|status| matches!(status, BackendStatus::Stopped));
                let held = tokio::time::timeout(ADMIT_WAIT, held).await;
                assert!(held.is_ok_and(|seen| seen.is_ok()), "the lifetime holds");
            } else {
                assert!(attached(&ops, &home).await, "generation 1 attached");
            }
            commit(&control, http_restart(false));
            wait_until(ADMIT_WAIT, || publish.entered()).await
        };
        tokio::select! { biased;
            entered = observe => entered,
            exit = lifetime => panic!("childless {childless}: the lifetime ended first: {exit:?}"),
        }
        // The lifetime future drops here, cut at its await.
    };
    drop(supervisor);
    let refused = !replacement_claims(&home);
    publish.release();
    let freed = wait_until(ADMIT_WAIT, || replacement_claims(&home)).await;
    assert!(entered, "childless {childless}: the writer was admitted");
    assert!(
        refused,
        "childless {childless}: a replacement took the machine claim after the owner was cut \
         while the old writer was admitted"
    );
    assert!(
        freed,
        "childless {childless}: the claim frees once the writer finishes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_cannot_claim_after_the_owner_is_cut_mid_publication() {
    cut_owner_keeps_the_claim(false, Write::HoldLock).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_replacement_cannot_claim_after_the_owner_is_cut_mid_publication() {
    cut_owner_keeps_the_claim(true, Write::HoldLock).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_cannot_claim_after_the_owner_is_cut_before_publication() {
    cut_owner_keeps_the_claim(false, Write::GateFirst).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn childless_replacement_cannot_claim_after_the_owner_is_cut_before_publication() {
    cut_owner_keeps_the_claim(true, Write::GateFirst).await;
}
