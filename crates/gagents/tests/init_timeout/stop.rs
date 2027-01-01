//! Exit (1): a never-initialized run whose terminal is pending or live is stopped through
//! its terminal and failed with the selection's error.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_agents::capture::{
    CapturedOutput, EndedRun, HOST_DEADLINE, Held, RunTerminal, StopEffect, StopFailure,
    StopOutcome, TerminalIncarnation,
};
use gobby_agents::effects::EffectFailure;
use gobby_agents::init_timeout::{UninitializedRun, stop_uninitialized_run};
use gobby_agents::retry::{TerminationRetry, retry_termination, termination_candidates};
use gobby_agents::runs::RunStatus;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::route_family::BoxFut;

use super::*;

const OUTPUT: &str = "synthetic pane line";

/// A host terminal that records each capture and stop, and can let a rival writer change
/// the database as one of them begins.
struct Pane<'a> {
    present: AtomicBool,
    stop_fails: bool,
    effects: Mutex<Vec<&'static str>>,
    meanwhile: Option<(&'static str, &'a Pool, String)>,
    /// The attempt the host holds, or `None` to answer every binding as its own.
    attempt: Option<i32>,
    /// Every host call, with the attempt it was bound to.
    calls: Mutex<Vec<(&'static str, Option<TerminalIncarnation>)>>,
    /// The SQLSTATE of each rival write refused because the row was held.
    refused: Mutex<Vec<String>>,
    /// Whether the rival write is left waiting on a held row when the host call returns.
    queues: bool,
    /// The rival write left waiting, which counts the rows it changed once it lands.
    queued: Mutex<Option<tokio::task::JoinHandle<u64>>>,
    /// Whether the queued rival write was seen blocked before the host call returned.
    waited: AtomicBool,
}

impl<'a> Pane<'a> {
    fn live() -> Self {
        Self {
            present: AtomicBool::new(true),
            stop_fails: false,
            effects: Mutex::new(Vec::new()),
            meanwhile: None,
            attempt: None,
            calls: Mutex::new(Vec::new()),
            refused: Mutex::new(Vec::new()),
            queues: false,
            queued: Mutex::new(None),
            waited: AtomicBool::new(false),
        }
    }

    fn holding(attempt: i32) -> Self {
        Self {
            attempt: Some(attempt),
            ..Self::live()
        }
    }

    /// Records the call, and says whether the host holds an attempt other than the bound one.
    fn other_attempt(&self, call: &'static str, bound: Option<&TerminalIncarnation>) -> bool {
        self.calls
            .lock()
            .expect("call recorder")
            .push((call, bound.cloned()));
        matches!((bound, self.attempt), (Some(bound), Some(holding)) if bound.attempt_generation != holding)
    }

    fn calls(&self) -> Vec<(&'static str, Option<TerminalIncarnation>)> {
        self.calls.lock().expect("call recorder").clone()
    }

    fn failing_to_stop() -> Self {
        Self {
            stop_fails: true,
            ..Self::live()
        }
    }

    /// Runs `statement` on its own connection as the `effect` begins.
    fn meanwhile(effect: &'static str, pool: &'a Pool, statement: String) -> Self {
        Self {
            meanwhile: Some((effect, pool, statement)),
            ..Self::live()
        }
    }

    /// Like [`Pane::meanwhile`], but the rival write is left waiting on the held row, and
    /// [`Pane::landed`] awaits it.
    fn queuing(effect: &'static str, pool: &'a Pool, statement: String) -> Self {
        Self {
            queues: true,
            ..Self::meanwhile(effect, pool, statement)
        }
    }

    /// The rows the queued rival write changed once it landed.
    async fn landed(&self) -> u64 {
        let queued = self.queued.lock().expect("queued rival").take();
        queued
            .expect("the rival write was queued")
            .await
            .expect("queued rival task")
    }

    async fn begin(&self, effect: &'static str) {
        self.effects.lock().expect("effect recorder").push(effect);
        let Some((during, pool, statement)) = &self.meanwhile else {
            return;
        };
        if *during == effect && self.queues {
            let rival = pool.get().await.expect("rival connection");
            let pid: i32 = rival
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .expect("rival backend")
                .get(0);
            let statement = statement.clone();
            let queued = tokio::spawn(async move {
                rival
                    .execute(statement.as_str(), &[])
                    .await
                    .expect("queued rival write")
            });
            *self.queued.lock().expect("queued rival") = Some(queued);
            let waited = is_blocked(pool, pid).await;
            self.waited.store(waited, Ordering::SeqCst);
        } else if *during == effect {
            let rival = pool.get().await.expect("rival connection");
            if let Err(error) = rival.batch_execute(statement).await {
                let code = error.code().map(|code| code.code().to_owned());
                assert_eq!(code.as_deref(), Some("55P03"), "rival write: {error}");
                self.refused.lock().expect("refusal recorder").extend(code);
            }
        }
    }

    fn effects(&self) -> Vec<&'static str> {
        self.effects.lock().expect("effect recorder").clone()
    }

    fn refused(&self) -> Vec<String> {
        self.refused.lock().expect("refusal recorder").clone()
    }
}

impl RunTerminal for Pane<'_> {
    fn present<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async move {
            if self.other_attempt("present", bound) {
                return Ok(Held::OtherAttempt);
            }
            Ok(Held::Attempt(self.present.load(Ordering::SeqCst)))
        })
    }

    fn capture<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async move {
            let other = self.other_attempt("capture", bound);
            self.begin("capture").await;
            if other {
                return Ok(Held::OtherAttempt);
            }
            Ok(Held::Attempt(Some(CapturedOutput {
                text: OUTPUT.to_owned(),
                truncated: false,
                dropped_bytes: None,
                total_bytes: None,
            })))
        })
    }

    fn stop<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move {
            let other = self.other_attempt("stop", bound);
            self.begin("stop").await;
            if other {
                return Ok(Held::OtherAttempt);
            }
            if self.stop_fails {
                return Err(EffectFailure {
                    code: "synthetic_host_failure".to_owned(),
                    stage: None,
                });
            }
            self.present.store(false, Ordering::SeqCst);
            Ok(Held::Attempt(StopOutcome::Confirmed))
        })
    }
}

async fn stop(
    pool: &Pool,
    pane: &Pane<'_>,
    run: &UninitializedRun,
) -> Result<Option<EndedRun>, StopFailure> {
    stop_uninitialized_run(
        pool,
        pane,
        ignore_transitions(),
        MACHINE,
        INIT_TIMEOUT,
        run,
        &[],
    )
    .await
}

/// The stored terminal intent: its action, and whether a request time is stored.
async fn intent(pool: &Pool, run: Uuid) -> (Option<String>, bool) {
    let client = pool.get().await.expect("read connection");
    let row = client
        .query_one(
            "SELECT pending_terminal_action, termination_requested_at IS NOT NULL
             FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await
        .expect("stored intent");
    (row.get(0), row.get(1))
}

async fn seed_with_terminal(pool: &Pool, run: Uuid, state: &str) -> Uuid {
    seed_uninitialized(pool, run).await;
    seed_terminal(pool, run, state).await
}

fn killed() -> EndedRun {
    EndedRun {
        status: RunStatus::Error,
        ended_here: true,
        effect: StopEffect::Killed,
    }
}

/// An initialization stop holds the run row through the host stop, as a retry's does.
#[test]
fn a_run_write_during_an_admitted_initialization_stop_finds_the_row_held() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::meanwhile(
            "stop",
            pool,
            format!(
                "UPDATE agent_runs SET updated_at = updated_at
                 WHERE id IN (SELECT id FROM agent_runs WHERE id = '{}' FOR UPDATE NOWAIT)",
                run_id(1)
            ),
        );

        let ended = stop(pool, &pane, &run).await;

        assert_eq!(pane.refused(), ["55P03"]);
        assert!(
            matches!(ended, Ok(Some(ended)) if ended == killed()),
            "{ended:?}"
        );
        assert_eq!(status(pool, run_id(1)).await, "error");
    });
}

#[test]
fn a_run_with_a_live_terminal_is_stopped_and_fails_with_the_timeout_error() {
    fixture(async |pool| {
        let terminal = seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::live();

        let ended = stop(pool, &pane, &run).await;

        assert!(
            matches!(ended, Ok(Some(ended)) if ended == killed()),
            "{ended:?}"
        );
        assert_eq!(pane.effects(), ["capture", "stop"]);
        let expected = format!(
            "{ERROR}\n\n--- Last 20 lines of terminal output ---\n{OUTPUT}\n\
             [full capture in agent_runs.result]"
        );
        assert_eq!(
            stored(pool, run_id(1)).await,
            ("error".to_owned(), Some(expected), None, true, [0, 0])
        );
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(child_status(pool, run_id(1)).await, "expired");
        assert_eq!(terminal_state(pool, terminal).await, "exited");
    });
}

#[test]
fn a_run_with_a_pending_terminal_is_stopped_too() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "pending").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::live();

        let ended = stop(pool, &pane, &run).await;

        assert!(
            matches!(ended, Ok(Some(ended)) if ended == killed()),
            "{ended:?}"
        );
        assert_eq!(pane.effects(), ["capture", "stop"]);
        assert_eq!(status(pool, run_id(1)).await, "error");
    });
}

#[test]
fn a_process_or_neither_exit_is_not_stopped() {
    fixture(async |pool| {
        seed(
            pool,
            run_id(1),
            Seed {
                pid: Some(4_001),
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(1), AGE, "").await;
        seed_uninitialized(pool, run_id(2)).await;
        for n in [1, 2] {
            let run = selection_of(pool, run_id(n)).await;
            let pane = Pane::live();

            let outcome = stop(pool, &pane, &run).await;

            assert!(matches!(outcome, Ok(None)), "run {n}: {outcome:?}");
            assert!(pane.effects().is_empty(), "run {n}");
            assert_eq!(intent(pool, run_id(n)).await, (None, false), "run {n}");
            assert_eq!(status(pool, run_id(n)).await, "running", "run {n}");
        }
    });
}

#[test]
fn a_selection_gone_stale_before_the_stop_records_nothing_and_stops_nothing() {
    fixture(async |pool| {
        let mut terminals = Vec::new();
        for n in 1..=4 {
            terminals.push(seed_with_terminal(pool, run_id(n), "live").await);
        }
        let runs = [
            selection_of(pool, run_id(1)).await,
            selection_of(pool, run_id(2)).await,
            selection_of(pool, run_id(3)).await,
            selection_of(pool, run_id(4)).await,
        ];
        let replacement = Uuid::from_u128(run_id(4).as_u128() + 3_000);
        let client = pool.get().await.expect("change connection");
        client
            .batch_execute(&format!(
                "UPDATE sessions SET context_injected = TRUE
                   WHERE id = '{child}';
                 UPDATE agent_runs SET started_at = started_at + interval '1 second'
                   WHERE id = '{restarted}';
                 UPDATE terminals SET state = 'exited' WHERE id = '{exited}';
                 INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, created_at, updated_at, last_activity)
                 VALUES ('{replacement}', '{replacement}', '{MACHINE}', 'codex', '{PROJECT}',
                    600, 'active', '{replaced}', now() - interval '150 seconds',
                    now() - interval '150 seconds', now() - interval '150 seconds');
                 UPDATE agent_runs SET child_session_id = '{replacement}'
                   WHERE id = '{replaced}'",
                child = Uuid::from_u128(run_id(1).as_u128() + 2_000),
                restarted = run_id(2),
                exited = terminals[2],
                replaced = run_id(4),
            ))
            .await
            .expect("change the runs");

        for (n, run) in (1..).zip(&runs) {
            let pane = Pane::live();

            let outcome = stop(pool, &pane, run).await;

            assert!(matches!(outcome, Ok(None)), "run {n}: {outcome:?}");
            assert!(pane.effects().is_empty(), "run {n}");
            assert_eq!(intent(pool, run_id(n)).await, (None, false), "run {n}");
            assert_eq!(status(pool, run_id(n)).await, "running", "run {n}");
        }
    });
}

#[test]
fn a_queued_run_with_a_live_terminal_is_refused_as_not_active() {
    fixture(async |pool| {
        seed(
            pool,
            run_id(1),
            Seed {
                status: "queued",
                ..running(AGE)
            },
        )
        .await;
        seed_child(pool, run_id(1), AGE, "").await;
        seed_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::live();

        let outcome = stop(pool, &pane, &run).await;

        assert!(
            matches!(
                outcome,
                Err(StopFailure::NotActive {
                    status: RunStatus::Queued
                })
            ),
            "{outcome:?}"
        );
        assert!(pane.effects().is_empty());
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "queued");
    });
}

#[test]
fn a_stop_the_host_refuses_keeps_the_recorded_intent() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::failing_to_stop();

        let outcome = stop(pool, &pane, &run).await;

        assert!(
            matches!(outcome, Err(StopFailure::Stop(Some(_)))),
            "{outcome:?}"
        );
        assert_eq!(pane.effects(), ["capture", "stop"]);
        assert_eq!(
            intent(pool, run_id(1)).await,
            (Some("fail".to_owned()), true)
        );
        assert_eq!(status(pool, run_id(1)).await, "running");
    });
}

/// Holds the run's row lock until the stop waits on it, then applies `change` and commits.
async fn race_the_stop(
    pool: &Pool,
    pane: &Pane<'_>,
    run: &UninitializedRun,
    change: String,
) -> (Result<Option<EndedRun>, StopFailure>, bool) {
    let blocker = pool.get().await.expect("blocker connection");
    blocker.batch_execute("BEGIN").await.expect("begin");
    blocker
        .execute(
            "SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run.id],
        )
        .await
        .expect("hold the run's lock");
    let settle = async {
        let mut waited = false;
        for _ in 0..500 {
            waited = blocker
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                       WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                    &[],
                )
                .await
                .expect("lock waiters")
                .get(0);
            if waited {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        blocker
            .batch_execute(&format!("{change}; COMMIT"))
            .await
            .expect("change the run");
        waited
    };
    tokio::join!(stop(pool, pane, run), settle)
}

async fn seed_stop_race(pool: &Pool) -> (UninitializedRun, UninitializedRun) {
    seed_with_terminal(pool, run_id(1), "live").await;
    seed_with_terminal(pool, run_id(2), "live").await;
    (
        selection_of(pool, run_id(1)).await,
        selection_of(pool, run_id(2)).await,
    )
}

#[test]
fn a_child_initialized_while_the_stop_waits_is_not_stopped() {
    fixture(async |pool| {
        let (control, raced) = seed_stop_race(pool).await;
        let child = Uuid::from_u128(run_id(2).as_u128() + 2_000);
        let control_pane = Pane::live();
        let raced_pane = Pane::live();

        let control_ended = stop(pool, &control_pane, &control).await;
        let (raced_outcome, waited) = race_the_stop(
            pool,
            &raced_pane,
            &raced,
            format!("UPDATE sessions SET context_injected = TRUE WHERE id = '{child}'"),
        )
        .await;

        assert!(
            matches!(control_ended, Ok(Some(ended)) if ended == killed()),
            "{control_ended:?}"
        );
        assert!(matches!(raced_outcome, Ok(None)), "{raced_outcome:?}");
        assert!(waited, "the stop never waited on the raced run's lock");
        assert!(raced_pane.effects().is_empty());
        assert_eq!(intent(pool, run_id(2)).await, (None, false));
        assert_eq!(status(pool, run_id(2)).await, "running");
    });
}

#[test]
fn a_run_restarted_while_the_stop_waits_is_not_stopped() {
    fixture(async |pool| {
        let (control, raced) = seed_stop_race(pool).await;
        let control_pane = Pane::live();
        let raced_pane = Pane::live();

        let control_ended = stop(pool, &control_pane, &control).await;
        let (raced_outcome, waited) = race_the_stop(
            pool,
            &raced_pane,
            &raced,
            format!(
                "UPDATE agent_runs SET started_at = started_at + interval '1 second'
                 WHERE id = '{}'",
                run_id(2)
            ),
        )
        .await;

        assert!(
            matches!(control_ended, Ok(Some(ended)) if ended == killed()),
            "{control_ended:?}"
        );
        assert!(matches!(raced_outcome, Ok(None)), "{raced_outcome:?}");
        assert!(waited, "the stop never waited on the raced run's lock");
        assert!(raced_pane.effects().is_empty());
        assert_eq!(intent(pool, run_id(2)).await, (None, false));
        assert_eq!(status(pool, run_id(2)).await, "running");
    });
}

#[test]
fn a_run_whose_child_moved_while_its_terminal_is_captured_is_not_stopped() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let replacement = Uuid::from_u128(run_id(1).as_u128() + 3_000);
        let pane = Pane::meanwhile(
            "capture",
            pool,
            format!(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, created_at, updated_at, last_activity)
                 VALUES ('{replacement}', '{replacement}', '{MACHINE}', 'codex', '{PROJECT}',
                    600, 'active', '{run}', now() - interval '150 seconds',
                    now() - interval '150 seconds', now() - interval '150 seconds');
                 UPDATE agent_runs SET child_session_id = '{replacement}' WHERE id = '{run}'",
                run = run_id(1)
            ),
        );

        let outcome = stop(pool, &pane, &run).await;

        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
        assert_eq!(pane.effects(), ["capture"]);
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "running");
    });
}

#[test]
fn a_run_restarted_while_its_terminal_is_captured_is_not_stopped() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        // The stop holds the run row, so a restart lands no later than the capture.
        let pane = Pane::meanwhile(
            "capture",
            pool,
            format!(
                "UPDATE agent_runs SET started_at = started_at + interval '1 second'
                 WHERE id = '{}'",
                run_id(1)
            ),
        );

        let outcome = stop(pool, &pane, &run).await;

        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
        assert_eq!(pane.effects(), ["capture"]);
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "running");
        assert_eq!(child_status(pool, run_id(1)).await, "active");
    });
}

/// Whether backend `pid` is seen blocked by another backend's lock. It reads the lock table,
/// which the pool's runtime role sees in full, where `pg_stat_activity` hides the wait of a
/// backend another login owns. The bound is the host's own deadline, since this runs inside
/// a host call whose answer is awaited no longer than that and a grace.
async fn is_blocked(pool: &Pool, pid: i32) -> bool {
    let observer = pool.get().await.expect("observer connection");
    let until = tokio::time::Instant::now() + HOST_DEADLINE;
    while tokio::time::Instant::now() < until {
        let blocked: bool = observer
            .query_one("SELECT cardinality(pg_blocking_pids($1)) > 0", &[&pid])
            .await
            .expect("blocking backends")
            .get(0);
        if blocked {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// Born passing: a restart that waits on the stop's run-row hold lands once the stop
/// releases, before the ending, so the ending finds the run restarted, leaves it running and
/// releases the intent.
#[test]
fn a_run_restarted_while_its_stop_holds_the_row_keeps_running() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::queuing(
            "stop",
            pool,
            format!(
                "UPDATE agent_runs SET started_at = started_at + interval '1 second'
                 WHERE id = '{}'",
                run_id(1)
            ),
        );

        let outcome = stop(pool, &pane, &run).await;
        let landed = pane.landed().await;

        assert!(
            matches!(
                outcome,
                Ok(Some(EndedRun {
                    status: RunStatus::Running,
                    ended_here: false,
                    effect: StopEffect::Killed,
                }))
            ),
            "{outcome:?}"
        );
        assert!(
            pane.waited.load(Ordering::SeqCst),
            "the restart was not seen waiting on the stop's row lock"
        );
        assert_eq!(landed, 1);
        assert_eq!(pane.effects(), ["capture", "stop"]);
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "running");
        assert_eq!(child_status(pool, run_id(1)).await, "active");
    });
}

/// The stored terminal intent in full: action, reason and request time.
pub(super) async fn stored_intent(
    pool: &Pool,
    run: Uuid,
) -> (Option<String>, Option<String>, Option<String>) {
    let client = pool.get().await.expect("read connection");
    let row = client
        .query_one(
            "SELECT pending_terminal_action, pending_terminal_reason,
                    termination_requested_at::text
             FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await
        .expect("stored intent");
    (row.get(0), row.get(1), row.get(2))
}

#[test]
fn a_run_with_an_intent_already_pending_is_not_stopped_and_keeps_that_intent() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let client = pool.get().await.expect("change connection");
        client
            .batch_execute(&format!(
                "UPDATE agent_runs
                   SET pending_terminal_action = 'cancel',
                       pending_terminal_reason = 'synthetic prior reason',
                       termination_requested_at = now() - interval '5 seconds'
                 WHERE id = '{}'",
                run_id(1)
            ))
            .await
            .expect("prior intent");
        let prior = stored_intent(pool, run_id(1)).await;
        let pane = Pane::live();

        let outcome = stop(pool, &pane, &run).await;

        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
        assert!(pane.effects().is_empty());
        assert_eq!(stored_intent(pool, run_id(1)).await, prior);
        assert_eq!(prior.0.as_deref(), Some("cancel"));
        assert_eq!(status(pool, run_id(1)).await, "running");
    });
}

#[test]
fn a_superseded_run_whose_intent_was_rewritten_keeps_the_rewritten_intent() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let replacement = Uuid::from_u128(run_id(1).as_u128() + 3_000);
        let pane = Pane::meanwhile(
            "capture",
            pool,
            format!(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, created_at, updated_at, last_activity)
                 VALUES ('{replacement}', '{replacement}', '{MACHINE}', 'codex', '{PROJECT}',
                    600, 'active', '{run}', now() - interval '150 seconds',
                    now() - interval '150 seconds', now() - interval '150 seconds');
                 UPDATE agent_runs
                   SET child_session_id = '{replacement}',
                       pending_terminal_reason = 'synthetic rival reason',
                       termination_requested_at = termination_requested_at + interval '1 second'
                 WHERE id = '{run}'",
                run = run_id(1)
            ),
        );

        let outcome = stop(pool, &pane, &run).await;

        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
        assert_eq!(pane.effects(), ["capture"]);
        let (action, reason, requested) = stored_intent(pool, run_id(1)).await;
        assert_eq!(action.as_deref(), Some("fail"));
        assert_eq!(reason.as_deref(), Some("synthetic rival reason"));
        assert!(requested.is_some());
        assert_eq!(status(pool, run_id(1)).await, "running");
    });
}

#[test]
fn a_terminal_of_another_owner_is_not_stopped_for_an_init_timeout() {
    fixture(async |pool| {
        let terminal = seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let client = pool.get().await.expect("change connection");
        client
            .execute(
                "UPDATE terminals SET agent_run_id = NULL WHERE id = $1",
                &[&terminal],
            )
            .await
            .expect("unbind the terminal");
        let pane = Pane::live();

        let outcome = stop(pool, &pane, &run).await;

        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
        assert!(pane.calls().is_empty(), "{:?}", pane.calls());
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "running");
    });
}

/// Another writer's intent takes the run over. Before the stop is sent nothing is stopped, and
/// after it the run is not ended with this stop's reason. The other intent stays either way.
#[test]
fn a_rival_intent_during_an_init_timeout_stop_takes_the_run_over() {
    fixture(async |pool| {
        for n in [1, 2] {
            seed_with_terminal(pool, run_id(n), "live").await;
        }
        let rival = |run: Uuid| {
            format!(
                "UPDATE agent_runs
                   SET pending_terminal_action = 'cancel',
                       pending_terminal_reason = 'synthetic rival reason',
                       termination_requested_at = termination_requested_at + interval '1 second'
                 WHERE id = '{run}'"
            )
        };
        let first = selection_of(pool, run_id(1)).await;
        let second = selection_of(pool, run_id(2)).await;
        let captured = Pane::meanwhile("capture", pool, rival(run_id(1)));
        let stopped = Pane::queuing("stop", pool, rival(run_id(2)));

        let before = stop(pool, &captured, &first).await;
        let after = stop(pool, &stopped, &second).await;
        let landed = stopped.landed().await;

        assert!(matches!(before, Ok(None)), "{before:?}");
        assert_eq!(captured.effects(), ["capture"]);
        assert!(
            matches!(
                after,
                Ok(Some(EndedRun {
                    status: RunStatus::Running,
                    ended_here: false,
                    effect: StopEffect::Killed,
                }))
            ),
            "{after:?}"
        );
        assert_eq!(landed, 1);
        for run in [run_id(1), run_id(2)] {
            let (action, reason, _) = stored_intent(pool, run).await;
            assert_eq!(action.as_deref(), Some("cancel"));
            assert_eq!(reason.as_deref(), Some("synthetic rival reason"));
            assert_eq!(status(pool, run).await, "running");
        }
    });
}

#[test]
fn a_capture_conflict_on_the_same_run_is_reported_as_a_conflict_and_keeps_the_intent() {
    fixture(async |pool| {
        seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::meanwhile(
            "capture",
            pool,
            format!(
                "UPDATE agent_runs SET capture_revision = capture_revision + 1
                 WHERE id = '{}'",
                run_id(1)
            ),
        );

        let outcome = stop(pool, &pane, &run).await;

        assert!(
            matches!(outcome, Err(StopFailure::CaptureConflict)),
            "{outcome:?}"
        );
        assert_eq!(pane.effects(), ["capture"]);
        assert_eq!(
            intent(pool, run_id(1)).await,
            (Some("fail".to_owned()), true)
        );
        assert_eq!(status(pool, run_id(1)).await, "running");
    });
}

async fn set_attempt(pool: &Pool, terminal: Uuid, attempt: i32) {
    let client = pool.get().await.expect("attempt connection");
    client
        .execute(
            "UPDATE terminals SET attempt_generation = $1 WHERE id = $2",
            &[&attempt, &terminal],
        )
        .await
        .expect("set the terminal's attempt");
}

#[test]
fn an_init_timeout_stop_binds_every_host_call_to_the_attempt_it_requalified() {
    fixture(async |pool| {
        let terminal = seed_with_terminal(pool, run_id(1), "live").await;
        set_attempt(pool, terminal, 3).await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::holding(3);

        let ended = stop(pool, &pane, &run).await;

        let bound = Some(TerminalIncarnation {
            terminal_id: terminal,
            attempt_generation: 3,
            host_epoch: Some("synthetic-epoch".to_owned()),
        });
        assert_eq!(
            pane.calls(),
            ["present", "capture", "present", "present", "stop"].map(|call| (call, bound.clone()))
        );
        assert!(
            matches!(ended, Ok(Some(ended)) if ended == killed()),
            "{ended:?}"
        );
    });
}

/// Refuses every hand-off: a withdrawn intent has none.
struct NoDelivery;

impl CompletionDelivery for NoDelivery {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        panic!("a replacement's completion was handed off: {handoff:?}");
    }
}

/// The intent of a stop that was cut short is for the attempt that never initialized.
#[test]
fn a_retry_of_a_cut_short_init_timeout_stop_leaves_a_replacement() {
    fixture(async |pool| {
        let terminal = seed_with_terminal(pool, run_id(1), "live").await;
        set_attempt(pool, terminal, 3).await;
        let run = selection_of(pool, run_id(1)).await;
        let cut_short = stop(pool, &Pane::failing_to_stop(), &run).await;
        let kept = intent(pool, run_id(1)).await;
        set_attempt(pool, terminal, 4).await;
        let candidates = termination_candidates(pool, MACHINE, 10)
            .await
            .expect("read candidates");
        let pane = Pane::live();

        let retried = retry_termination(
            pool,
            &pane,
            &NoDelivery,
            ignore_transitions(),
            &TerminationRetry {
                candidate: &candidates[0],
                counters: [0, 0],
                close_details: None,
                sandbox_violations: None,
                held_terminals: &[],
            },
        )
        .await;

        assert!(
            matches!(cut_short, Err(StopFailure::Stop(_))),
            "{cut_short:?}"
        );
        assert_eq!(kept, (Some("fail".to_owned()), true));
        assert!(matches!(retried, Ok(None)), "{retried:?}");
        assert!(pane.calls().is_empty(), "{:?}", pane.calls());
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "running");
        assert_eq!(terminal_state(pool, terminal).await, "live");
    });
}

/// The ending is bound to the attempt that was stopped, not to one that takes its place.
#[test]
fn an_attempt_that_appears_during_an_init_timeout_stop_is_not_ended() {
    fixture(async |pool| {
        let terminal = seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let respawn = format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1
             WHERE id = '{terminal}'"
        );
        let pane = Pane::meanwhile("stop", pool, respawn);

        let outcome = stop(pool, &pane, &run).await;

        assert!(
            matches!(
                outcome,
                Ok(Some(EndedRun {
                    status: RunStatus::Running,
                    ended_here: false,
                    effect: StopEffect::Killed,
                }))
            ),
            "{outcome:?}"
        );
        assert!(pane.refused().is_empty(), "{:?}", pane.refused());
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "running");
        assert_eq!(terminal_state(pool, terminal).await, "live");
    });
}

#[test]
fn an_init_timeout_stop_that_finds_another_attempt_releases_its_intent() {
    fixture(async |pool| {
        let terminal = seed_with_terminal(pool, run_id(1), "live").await;
        let run = selection_of(pool, run_id(1)).await;
        let pane = Pane::holding(2);

        let outcome = stop(pool, &pane, &run).await;

        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
        assert!(pane.effects().is_empty());
        assert_eq!(intent(pool, run_id(1)).await, (None, false));
        assert_eq!(status(pool, run_id(1)).await, "running");
        assert_eq!(terminal_state(pool, terminal).await, "live");
    });
}
