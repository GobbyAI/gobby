//! Signal stops and Python's own handlers: a CLI marker reaches Python unchanged, a signal stop
//! writes and reads nothing before SIGTERM, and a restart's `drain_terminals` reaches Python's
//! intent callback.

use sha2::{Digest, Sha256};

use super::*;

/// The SHA-256 of `bytes` in lowercase hex, as the fixture records each marker file.
fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The marker files' SHA-256s the fixture recorded at spawn 1's SIGTERM.
fn shas_at_sigterm(home: &Path) -> (Value, Value) {
    let marker = sigterm_of(home, 1)
        .map(|record| record["marker"].clone())
        .unwrap_or_default();
    (marker["active_sha"].clone(), marker["source_sha"].clone())
}

/// The SHA-256s of both marker files now, as the fixture would record them.
fn shas_now(home: &Path) -> (Value, Value) {
    let [active, source] = marker_files(home).map(|bytes| match bytes {
        Some(bytes) => json!(sha_hex(&bytes)),
        None => Value::Null,
    });
    (active, source)
}

/// Spawn 1's intent callback records from Python's own signal handler.
fn intents(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("intent.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["spawn"] == json!(1))
        .map(|record| json!([record["intent"], record["drain_terminals"]]))
        .collect()
}

fn handler_script() -> Value {
    json!({ "periodic_groups": [FREE_A, FREE_B], "python_handlers": true })
}

/// What one signal stop showed.
struct SignalRun {
    exit: anyhow::Result<SupervisorExit>,
    /// The marker files' SHA-256s just before the signal.
    before: (Value, Value),
    termed: bool,
}

/// Generation 1 attaches, `prepare` runs against the home, then gdaemon's shutdown watch flips.
async fn run_signal(home: &Path, script: &Value, prepare: impl FnOnce(&Path)) -> SignalRun {
    let mut supervisor = stop_supervisor(home, script);
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (before, termed)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            prepare(home);
            let before = shas_now(home);
            life.signal();
            let termed = life
                .wait(SPAWN_WAIT, || sigterm_of(home, 1).is_some())
                .await;
            (before, termed)
        })
        .await;
    SignalRun {
        exit,
        before,
        termed,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_with_terminals_reaches_python_as_drain_terminals() {
    let mut seen = Vec::new();
    for drain_terminals in [true, false] {
        let tempdir = tempfile::tempdir().expect("a temporary home");
        let home = tempdir.path();
        let mut supervisor = stop_supervisor(home, &handler_script());
        let control = supervisor.stop_control();
        let ops = supervisor.worker_ops();
        let life = Lifetime::new();
        let (exit, respawned) = life
            .run(&mut supervisor, async {
                assert!(attached(&ops, home).await, "generation 1 attached");
                commit(&control, http_restart(drain_terminals));
                respawned(&life, &ops, home).await
            })
            .await;
        seen.push(json!({
            "drain_terminals": drain_terminals,
            "intents": intents(home),
            "exit_ok": exit.is_ok(),
            "respawned": respawned,
        }));
    }
    assert_eq!(
        seen,
        [
            json!({
                "drain_terminals": true,
                "intents": [["restart", true]],
                "exit_ok": true,
                "respawned": true,
            }),
            json!({
                "drain_terminals": false,
                "intents": [["restart", false]],
                "exit_ok": true,
                "respawned": true,
            }),
        ],
        "Python's intent callback received each restart's drain_terminals"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_stop_keeps_fresh_cli_marker() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let run = run_signal(home, &free_groups_script(), |home| {
        python_write(home, "cli_restart", "restart", &json!({}));
    })
    .await;
    assert!(run.termed, "the signal stop's SIGTERM reached the worker");
    assert_ne!(run.before.0, Value::Null, "the CLI wrote its marker");
    assert_eq!(
        shas_at_sigterm(home),
        run.before,
        "both marker files reached SIGTERM byte for byte as the CLI wrote them"
    );
    assert_eq!(
        sigterm_of(home, 1).map(|record| record["marker"]["source"].clone()),
        Some(json!("cli_restart")),
        "Python's reader saw the CLI's marker"
    );
    assert_eq!(
        run.exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "a signal stop with a restart marker stops (J13a): {:?}",
        run.exit
    );
    assert!(!booted_after(home, 1), "the signal stop spawned nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_stop_without_marker_writes_none() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let run = run_signal(home, &free_groups_script(), |_| {}).await;
    assert!(run.termed, "the signal stop's SIGTERM reached the worker");
    assert_eq!(
        sigterm_of(home, 1).map(|record| record["marker"]["source"].clone()),
        Some(json!("external_sigterm")),
        "Python's reader found no marker at SIGTERM"
    );
    assert_eq!(
        marker_files(home),
        [None, None],
        "the signal stop wrote neither marker file"
    );
    assert_eq!(
        run.exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "a signal stop without a marker stops: {:?}",
        run.exit
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_stop_reads_no_marker_before_sigterm() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let (held, parked, hold) = {
        let (held, receiver) = watch::channel(true);
        let parked = Arc::new(tokio::sync::Notify::new());
        let hold = crate::lifecycle::shutdown_intent::ExitReadHold {
            held: receiver,
            parked: Arc::clone(&parked),
        };
        (held, parked, hold)
    };
    let mut supervisor = stop_supervisor(home, &free_groups_script());
    supervisor.hold_exit_reads(hold);
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, (signalled, read_parked)) = life
        .run(&mut supervisor, async {
            assert!(attached(&ops, home).await, "generation 1 attached");
            let parked_read = parked.notified();
            tokio::pin!(parked_read);
            parked_read.as_mut().enable();
            let signalled = wall_ms();
            life.signal();
            life.wait(SPAWN_WAIT, || sigterm_of(home, 1).is_some())
                .await;
            let read_parked = tokio::time::timeout(DRAIN_BOUND, parked_read).await.is_ok();
            held.send_replace(false);
            (signalled, read_parked)
        })
        .await;
    let bound = u64::try_from((budget::SIGNAL_DISPATCH + HANDLER_SLACK).as_millis())
        .expect("the bound fits");
    let after = sigterm_ms(home, 1).map(|ms| ms.saturating_sub(signalled));
    assert!(
        after.is_some_and(|after| after <= bound),
        "SIGTERM reached the worker at once, with no marker read in front of it: {after:?} ms"
    );
    assert!(
        read_parked,
        "the marker read came after the exit, at the hold"
    );
    assert_eq!(
        exit.as_ref().ok(),
        Some(&SupervisorExit::Stopped),
        "the released read ends the signal stop: {exit:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_write_then_signal_reaches_python_unchanged() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let run = run_signal(home, &handler_script(), |home| {
        python_write(
            home,
            "cli_restart",
            "restart",
            &json!({ "drain_terminals": true }),
        );
    })
    .await;
    assert!(run.termed, "the signal stop's SIGTERM reached the worker");
    assert_eq!(
        shas_at_sigterm(home),
        run.before,
        "both marker files reached SIGTERM byte for byte as the CLI wrote them"
    );
    assert_eq!(
        intents(home),
        [json!(["restart", true])],
        "Python's own handler read the CLI's restart with drain_terminals"
    );
    assert_eq!(
        run.exit.as_ref().ok(),
        Some(&SupervisorExit::StopTerminals),
        "a signal stop with a terminals restart marker ends StopTerminals (J13a): {:?}",
        run.exit
    );
}

fn free_groups_script() -> Value {
    json!({ "periodic_groups": [FREE_A, FREE_B] })
}
