//! An admitted stop holds the run row from its last check through the host stop, so a
//! lifecycle writer that arrives meanwhile waits for the stop instead of changing the run
//! under it. The capture before it holds nothing. The host settles each stop within its
//! deadline, the row is held no longer than the ceiling, and a stop whose outcome is unknown
//! keeps the intent and is never dispatched twice while it can still take effect.

use std::thread::JoinHandle;
use std::time::Instant;

use super::*;

type Written = Result<u64, Option<String>>;

/// Names the writer's connection, so its lock wait can be seen.
const WRITER: &str = "SET LOCAL application_name = 'gobby-gdaemon-row-writer'";

/// A write that changes nothing on the run row.
fn plain_write() -> String {
    format!("UPDATE agent_runs SET updated_at = updated_at WHERE id = '{RUN}'")
}

/// The same write, refused at once when another transaction holds the row.
fn write_without_waiting() -> String {
    format!(
        "UPDATE agent_runs SET updated_at = updated_at
         WHERE id IN (SELECT id FROM agent_runs WHERE id = '{RUN}' FOR UPDATE NOWAIT)"
    )
}

/// Runs `preamble` then `statement` in one transaction on its own connection.
fn write_row(url: String, preamble: String, statement: String) -> JoinHandle<Written> {
    std::thread::spawn(move || {
        let mut client = connect_readwrite_without_grant(&url).expect("writer connection");
        let mut tx = client.transaction().expect("writer transaction");
        tx.batch_execute(&preamble).expect("writer preamble");
        let written = tx
            .execute(statement.as_str(), &[])
            .map_err(|error| error.code().map(|code| code.code().to_owned()))?;
        tx.commit()
            .map_err(|error| error.code().map(|code| code.code().to_owned()))?;
        Ok(written)
    })
}

/// Whether the writer was seen waiting on a lock before it finished.
fn parks(url: &str, writer: &JoinHandle<Written>) -> bool {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let mut client = connect_readwrite_without_grant(url).expect("observer connection");
                let started = Instant::now();
                while started.elapsed() < Duration::from_secs(3) {
                    let waiting: i64 = client
                        .query_one(
                            "SELECT count(*) FROM pg_stat_activity
                             WHERE datname = current_database()
                               AND application_name = 'gobby-gdaemon-row-writer'
                               AND wait_event_type = 'Lock'",
                            &[],
                        )
                        .expect("lock wait read")
                        .get(0);
                    if waiting > 0 {
                        return true;
                    }
                    if writer.is_finished() {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                false
            })
            .join()
            .expect("lock observer")
    })
}

/// A running run with a live terminal and a recorded fail intent.
fn seeded() -> (Fixture, TerminationCandidate) {
    seeded_with("fail", TerminalAction::Fail)
}

/// A running run with a live terminal and a recorded `action` intent. A completion's result
/// is already stored, so it takes no capture before the stop.
fn seeded_with(stored: &str, action: TerminalAction) -> (Fixture, TerminationCandidate) {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", Some(stored));
    fixture.seed_terminal(RUN, "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs
           SET pending_terminal_reason = '{TERMINATE_REASON}',
               termination_requested_at = to_timestamp(20)
         WHERE id = '{RUN}'"
    ));
    let candidate = TerminationCandidate {
        requested_at: stamped(20),
        ..interrupted(RUN, Some(action), Some(TERMINATE_REASON))
    };
    (fixture, candidate)
}

/// Takes `lock` in a transaction on its own connection, and returns once it is held. The
/// transaction commits after `held`.
fn hold(url: String, lock: String, held: Duration) -> JoinHandle<()> {
    let (locked, taken) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let mut client = connect_readwrite_without_grant(&url).expect("holder connection");
        let mut tx = client.transaction().expect("holder transaction");
        tx.batch_execute(&lock).expect("holder lock");
        locked.send(()).expect("holder signal");
        std::thread::sleep(held);
        tx.commit().expect("holder release");
    });
    taken.recv().expect("the holder took its lock");
    holder
}

/// Retries a completion whose `lock` another transaction takes at the presence check before
/// the stop and keeps for `held`. Returns the outcome, how long the retry took, the host
/// effects and the stored run.
fn retry_while_held(
    lock: String,
    held: Duration,
) -> (
    Result<Option<EndedRun>, StopFailure>,
    Duration,
    Vec<&'static str>,
    Value,
) {
    let (fixture, candidate) = seeded_with("complete", TerminalAction::Complete);
    let url = fixture.database.url().to_owned();
    let holder = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&holder);
    // The first presence check is the stop's own: a completion with its result stored
    // writes nothing between it and the stop's transaction.
    let terminal = FakeTerminal::live().hooked("present", move || {
        let mut slot = slot.lock().expect("holder slot");
        if slot.is_none() {
            *slot = Some(hold(url.clone(), lock.clone(), held));
        }
    });
    let started = Instant::now();
    let outcome = retried(&fixture, &terminal, &candidate);
    let elapsed = started.elapsed();
    holder
        .lock()
        .expect("holder slot")
        .take()
        .expect("the holder started at the presence check")
        .join()
        .expect("holder");
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    (outcome, elapsed, terminal.effects(), run)
}

/// How long the rivals below keep their locks: well past the stop's own lock wait.
const ROW_HELD: Duration = Duration::from_secs(2);

/// Born passing: the stop's own lock deadline ends its wait for a held run row before any
/// host call, and the pool rolls back with the intent kept.
#[test]
fn an_admitted_stop_that_cannot_lock_the_run_row_dispatches_nothing() {
    let (outcome, elapsed, effects, run) = retry_while_held(
        format!("SELECT 1 FROM agent_runs WHERE id = '{RUN}' FOR UPDATE"),
        ROW_HELD,
    );
    let code = match &outcome {
        Err(StopFailure::Storage(RunReadError::Transaction(TransactionError::Server(error)))) => {
            error.code().map(|code| code.code().to_owned())
        }
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("55P03"), "{outcome:?}");
    assert!(elapsed < ROW_HELD, "{elapsed:?}");
    assert!(!effects.contains(&"stop"), "{effects:?}");
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], json!("complete"));
}

/// Born passing: a stop whose transaction gets the write fence only after the time the host
/// needs has run out is not dispatched, and the intent stays.
#[test]
fn an_admitted_stop_that_reaches_the_fence_too_late_is_not_dispatched() {
    let fence = WriteFence::new(DEPLOYMENT, 1).key();
    let (outcome, _, effects, run) = retry_while_held(
        format!("SELECT pg_advisory_xact_lock({fence})"),
        Duration::from_millis(1500),
    );
    assert!(
        matches!(outcome, Err(StopFailure::NotDispatched)),
        "{outcome:?}"
    );
    assert!(!effects.contains(&"stop"), "{effects:?}");
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], json!("complete"));
}

/// How long the fence holder below keeps the fence: past the ceiling, so a wait the stop
/// left behind is still waiting when the test looks for it.
const FENCE_HELD: Duration = Duration::from_secs(6);

/// The advisory-lock requests in `url`'s database that are still waiting.
fn advisory_waits(url: &str) -> i64 {
    let mut client = connect_readwrite_without_grant(url).expect("observer connection");
    client
        .query_one(
            "SELECT count(*) FROM pg_locks
             WHERE locktype = 'advisory' AND NOT granted
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            &[],
        )
        .expect("advisory waits")
        .get(0)
}

#[test]
fn an_admitted_stop_that_cannot_get_the_fence_leaves_no_wait_behind() {
    let (fixture, candidate) = seeded_with("complete", TerminalAction::Complete);
    let url = fixture.database.url().to_owned();
    let lock = format!(
        "SELECT pg_advisory_xact_lock({})",
        WriteFence::new(DEPLOYMENT, 1).key()
    );
    let holder = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&holder);
    let terminal = FakeTerminal::live().hooked("present", move || {
        let mut slot = slot.lock().expect("holder slot");
        if slot.is_none() {
            *slot = Some(hold(url.clone(), lock.clone(), FENCE_HELD));
        }
    });
    let started = Instant::now();
    let outcome = retried(&fixture, &terminal, &candidate);
    let elapsed = started.elapsed();
    let left_waiting = advisory_waits(fixture.database.url());
    holder
        .lock()
        .expect("holder slot")
        .take()
        .expect("the holder started at the presence check")
        .join()
        .expect("holder");
    fixture.teardown();
    assert!(
        matches!(outcome, Err(StopFailure::NotDispatched)),
        "{outcome:?}"
    );
    assert!(
        elapsed <= STOP_CEILING + Duration::from_millis(500),
        "{elapsed:?}"
    );
    assert!(!terminal.effects().contains(&"stop"));
    assert_eq!(left_waiting, 0, "the stop's fence wait outlived the call");
}

fn retried(
    fixture: &Fixture,
    terminal: &FakeTerminal,
    candidate: &TerminationCandidate,
) -> Result<Option<EndedRun>, StopFailure> {
    retry(fixture, terminal, candidate, [3, 4], false).0
}

fn ended_here(outcome: &Result<Option<EndedRun>, StopFailure>) -> bool {
    matches!(
        outcome,
        Ok(Some(EndedRun {
            ended_here: true,
            ..
        }))
    )
}

/// Retries with `statement` written during `effect` and awaited there.
fn retry_with_writer(
    effect: &'static str,
    preamble: &str,
    statement: String,
) -> (Vec<Written>, Value) {
    let (fixture, candidate) = seeded();
    let url = fixture.database.url().to_owned();
    let preamble = format!("{WRITER}; {preamble}");
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&written);
    let terminal = FakeTerminal::live().hooked(effect, move || {
        let ran = write_row(url.clone(), preamble.clone(), statement.clone())
            .join()
            .expect("writer");
        sink.lock().expect("write recorder").push(ran);
    });
    let outcome = retried(&fixture, &terminal, &candidate);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(ended_here(&outcome), "{effect}: {outcome:?}");
    let written = written.lock().expect("write recorder").clone();
    (written, run)
}

#[test]
fn a_run_write_during_an_admitted_stop_finds_the_row_held() {
    let (written, run) = retry_with_writer("stop", "", write_without_waiting());
    assert_eq!(written, [Err(Some("55P03".to_owned()))]);
    assert_eq!(run["status"], json!("error"));
}

/// Born passing: the capture takes no lock on the run.
#[test]
fn a_run_write_during_the_capture_before_an_admitted_stop_goes_through() {
    let (written, _) = retry_with_writer("capture", "", write_without_waiting());
    assert_eq!(written, [Ok(1)]);
}

#[test]
fn quiesce_runs_outside_the_run_lock() {
    let (written, run) = retry_with_writer("quiesce", "", write_without_waiting());
    assert_eq!(written, [Ok(1)], "quiesce must let the run writer through");
    assert_eq!(run["status"], json!("error"));
}

#[test]
fn unstopped_thread_keeps_the_pane() {
    let (fixture, candidate) = seeded();
    let failure = EffectFailure {
        code: "codex_thread_not_stopped".to_owned(),
        stage: None,
    };
    let terminal = FakeTerminal {
        quiesce_failure: Mutex::new(Some(failure.clone())),
        ..FakeTerminal::live()
    };
    let first = retried(&fixture, &terminal, &candidate);
    let after_refusal = stored_run(&fixture, RUN);
    let first_effects = terminal.effects();
    let second = retried(&fixture, &terminal, &candidate);
    fixture.teardown();

    assert!(
        matches!(&first, Err(StopFailure::Stop(Some(reported))) if *reported == failure),
        "quiesce refusal must prevent the pane stop: {first:?}"
    );
    assert!(!first_effects.contains(&"stop"));
    assert_eq!(after_refusal["status"], json!("running"));
    assert_eq!(
        after_refusal["pending_terminal_reason"],
        json!(TERMINATE_REASON)
    );
    assert!(ended_here(&second), "retry after quiesce: {second:?}");
}

#[test]
fn a_run_write_with_a_shorter_lock_deadline_rolls_back() {
    let (written, run) =
        retry_with_writer("stop", "SET LOCAL lock_timeout = '100ms'", plain_write());
    assert_eq!(written, [Err(Some("55P03".to_owned()))]);
    assert_eq!(run["status"], json!("error"));
}

#[test]
fn a_waiting_run_write_proceeds_once_the_stop_releases() {
    let (fixture, candidate) = seeded();
    let url = fixture.database.url().to_owned();
    let parked = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&parked);
    let terminal = FakeTerminal::live().hooked("stop", move || {
        let writer = write_row(url.clone(), format!("{WRITER};"), plain_write());
        let waited = parks(&url, &writer);
        *slot.lock().expect("writer slot") = Some((writer, waited));
    });
    let outcome = retried(&fixture, &terminal, &candidate);
    let (writer, waited) = parked
        .lock()
        .expect("writer slot")
        .take()
        .expect("the writer started during the stop");
    let written = writer.join().expect("writer");
    fixture.teardown();
    assert!(ended_here(&outcome), "{outcome:?}");
    assert!(waited, "the writer did not wait for the stop's row lock");
    assert_eq!(written, Ok(1));
}

#[test]
fn an_uncertain_stop_dispatches_no_second_stop_while_the_first_can_execute() {
    let (fixture, candidate) = seeded();
    let terminal = FakeTerminal {
        stop: StopReply::InFlight,
        ..FakeTerminal::live()
    };
    let first = retried(&fixture, &terminal, &candidate);
    let second = retried(&fixture, &terminal, &candidate);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(
        matches!(first, Err(StopFailure::StopUncertain)),
        "{first:?}"
    );
    assert!(
        matches!(second, Err(StopFailure::StopUncertain)),
        "{second:?}"
    );
    let dispatched = terminal.effects().iter().filter(|e| **e == "stop").count();
    assert_eq!(dispatched, 1, "a second stop was dispatched");
    let asked: Vec<_> = terminal
        .calls()
        .into_iter()
        .filter(|(call, _)| *call == "stop")
        .map(|(_, bound)| bound)
        .collect();
    assert_eq!(asked.len(), 2);
    assert!(asked[0].is_some());
    assert_eq!(asked[0], asked[1]);
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_reason"], json!(TERMINATE_REASON));
}

/// Born passing: a withdrawn stop settles, so the next pass stops the terminal.
#[test]
fn a_settled_stop_on_a_present_terminal_is_retried() {
    let (fixture, candidate) = seeded();
    let terminal = FakeTerminal {
        stop: StopReply::CancelsOnce,
        ..FakeTerminal::live()
    };
    let first = retried(&fixture, &terminal, &candidate);
    let second = retried(&fixture, &terminal, &candidate);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(matches!(first, Err(StopFailure::Stop(None))), "{first:?}");
    assert!(ended_here(&second), "{second:?}");
    let dispatched = terminal.effects().iter().filter(|e| **e == "stop").count();
    assert_eq!(dispatched, 2);
    assert_eq!(run["status"], json!("error"));
}

/// Born passing: pins the shipped ceiling and the deadline each stop is given.
#[test]
fn the_stop_deadline_fits_inside_the_ceiling() {
    assert_eq!(STOP_CEILING, Duration::from_secs(4));
    assert!(HOST_DEADLINE < STOP_CEILING);
    let (fixture, candidate) = seeded();
    let terminal = FakeTerminal::live();
    let outcome = retried(&fixture, &terminal, &candidate);
    fixture.teardown();
    assert!(ended_here(&outcome), "{outcome:?}");
    assert_eq!(terminal.deadlines(), [HOST_DEADLINE]);
}

#[test]
fn a_host_that_never_answers_releases_the_row_at_the_ceiling() {
    let (fixture, candidate) = seeded();
    let terminal = FakeTerminal {
        stop: StopReply::NeverAnswers,
        ..FakeTerminal::live()
    };
    let (outcome, elapsed) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-retry-candidate");
        let recorder = Recorder::new(&fixture, candidate.run_id, false);
        let request = TerminationRetry {
            candidate: &candidate,
            counters: [3, 4],
            close_details: None,
            sandbox_violations: None,
            held_terminals: &[],
        };
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            STOP_CEILING + Duration::from_secs(2),
            retry_termination(&pool, &terminal, &recorder, ignore_transitions(), &request),
        )
        .await;
        (outcome, started.elapsed())
    });
    let written = write_row(
        fixture.database.url().to_owned(),
        format!("{WRITER};"),
        write_without_waiting(),
    )
    .join()
    .expect("writer");
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(
        matches!(outcome, Ok(Err(StopFailure::StopUncertain))),
        "{outcome:?} after {elapsed:?}"
    );
    assert!(
        elapsed <= STOP_CEILING + Duration::from_millis(500),
        "{elapsed:?}"
    );
    assert_eq!(
        written,
        Ok(1),
        "the row stayed held after the call returned"
    );
    assert_eq!(run["status"], json!("running"));
}
