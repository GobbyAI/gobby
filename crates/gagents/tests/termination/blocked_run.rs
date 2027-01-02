//! Ending a run on its third identical refusal, as
//! `src/gobby/workflows/engine/enforcement_checks.py:285-318` does.

use std::collections::VecDeque;

use gobby_agents::blocked_run::{BlockedRunEnding, BlockedRunFacts, BlockedRunHost};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement::RunTermination as _;
use tokio::sync::Notify;

use super::*;

#[path = "blocked_run/lifetime.rs"]
mod lifetime;

const REFUSAL: &str = "synthetic third identical refusal";
const UNAVAILABLE: Result<(), DriverError> = Err(DriverError::SeamUnavailable);
const MACHINE: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0001);

/// Whether `event` happened before the test gave up on it.
async fn happened(event: &Notify) -> bool {
    tokio::time::timeout(Duration::from_secs(5), event.notified())
        .await
        .is_ok()
}

enum Reply {
    Terminal(Option<Arc<dyn RunTerminal>>),
    Fails,
    Panics,
}

fn on(terminal: &Arc<impl RunTerminal + 'static>) -> Reply {
    let terminal: Arc<dyn RunTerminal> = Arc::clone(terminal) as _;
    Reply::Terminal(Some(terminal))
}

/// What followed an ending, in the order it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    ClaimRecovered(Uuid),
    HandedOff,
    CleanedUp { run_id: Uuid, reap_sandbox: bool },
}

fn note(after: &Mutex<Vec<After>>, event: After) {
    after.lock().expect("event recorder").push(event);
}

/// Answers each question about a run with the next reply.
struct Host {
    replies: Mutex<VecDeque<Reply>>,
    asked: Mutex<Vec<Uuid>>,
    after: Arc<Mutex<Vec<After>>>,
}

impl BlockedRunHost for Host {
    fn facts(&self, run_id: Uuid) -> BoxFut<'_, Result<BlockedRunFacts, EffectFailure>> {
        Box::pin(async move {
            self.asked.lock().expect("question recorder").push(run_id);
            let reply = self.replies.lock().expect("host replies").pop_front();
            match reply {
                Some(Reply::Terminal(terminal)) => Ok(BlockedRunFacts {
                    machine_id: MACHINE,
                    terminal: terminal.map(|terminal| (terminal_for(run_id), terminal)),
                    counters: [3, 4],
                    sandbox_violations: Some(COUNTED),
                    held_terminals: vec![terminal_for(HELD_RUN)],
                }),
                Some(Reply::Fails) | None => Err(host_failure()),
                Some(Reply::Panics) => panic!("synthetic host panic"),
            }
        })
    }

    fn recover_claim(&self, run_id: Uuid) -> BoxFut<'_, ()> {
        Box::pin(async move { note(&self.after, After::ClaimRecovered(run_id)) })
    }

    fn clean_up(&self, run_id: Uuid, reap_sandbox: bool) -> BoxFut<'_, ()> {
        let event = After::CleanedUp {
            run_id,
            reap_sandbox,
        };
        Box::pin(async move { note(&self.after, event) })
    }
}

/// A run whose spawn is still in doubt, so its terminal keeps its state.
const HELD_RUN: Uuid = Uuid::from_u128(409);

/// A terminal whose stop waits until the test lets it go on.
struct HeldTerminal {
    inner: FakeTerminal,
    stopping: Notify,
    go_on: Notify,
}

impl HeldTerminal {
    fn live() -> Self {
        Self {
            inner: FakeTerminal::live(),
            stopping: Notify::new(),
            go_on: Notify::new(),
        }
    }
}

impl RunTerminal for HeldTerminal {
    fn present<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        self.inner.present(bound)
    }

    fn capture<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        self.inner.capture(bound)
    }

    fn stop<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
        deadline: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move {
            self.stopping.notify_one();
            self.go_on.notified().await;
            self.inner.stop(bound, deadline).await
        })
    }
}

/// Records each hand-off, and says when one came.
struct Announced {
    recorder: Recorder,
    delivered: Notify,
    after: Arc<Mutex<Vec<After>>>,
}

impl CompletionDelivery for Announced {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            note(&self.after, After::HandedOff);
            let accepted = self.recorder.deliver_completion(handoff).await;
            self.delivered.notify_one();
            accepted
        })
    }
}

/// The binding under test, with what it was given.
struct Binding {
    ending: BlockedRunEnding,
    host: Arc<Host>,
    delivery: Arc<Announced>,
}

impl Binding {
    fn new(fixture: &Fixture, replies: impl IntoIterator<Item = Reply>) -> Self {
        let pool = fixture.armed_pool("gobby-gdaemon-blocked-run-candidate");
        Self::on_pool(fixture, pool, replies)
    }

    fn on_pool(fixture: &Fixture, pool: Pool, replies: impl IntoIterator<Item = Reply>) -> Self {
        let after = Arc::new(Mutex::new(Vec::new()));
        let host = Arc::new(Host {
            replies: Mutex::new(replies.into_iter().collect()),
            asked: Mutex::new(Vec::new()),
            after: Arc::clone(&after),
        });
        let delivery = Arc::new(Announced {
            recorder: Recorder::new(fixture, RUN, false),
            delivered: Notify::new(),
            after,
        });
        let ending = BlockedRunEnding::new(
            Arc::new(pool),
            Arc::clone(&host) as _,
            Arc::clone(&delivery) as _,
            ignore_transitions(),
        );
        Self {
            ending,
            host,
            delivery,
        }
    }

    async fn fail(&self, run_id: Uuid) -> Result<(), DriverError> {
        self.ending.fail(&run_id.to_string(), REFUSAL).await
    }

    fn asked(&self) -> Vec<Uuid> {
        self.host.asked.lock().expect("question recorder").clone()
    }

    fn after(&self) -> Vec<After> {
        self.host.after.lock().expect("event recorder").clone()
    }

    fn deliveries(&self) -> Vec<Delivery> {
        std::mem::take(
            &mut *self
                .delivery
                .recorder
                .deliveries
                .lock()
                .expect("delivery recorder"),
        )
    }
}

fn failed_delivery() -> Delivery {
    existing_delivery(RUN, "error", "failed")
}

/// The run fails with the refusal's text, what the host knows about it is stored, and the
/// waiters hear of it once the ending is committed
/// (`src/gobby/mcp_proxy/tools/agent_cancellation.py:145-170`).
#[test]
fn a_third_refusal_ends_the_run_and_hands_it_off() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let metadata = sandboxed(&json!({}));
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET resume_metadata_json = '{metadata}' WHERE id = '{RUN}'"
    ));
    let terminal = Arc::new(FakeTerminal::live());
    let binding = Binding::new(&fixture, [on(&terminal)]);
    let outcome = runtime().block_on(binding.fail(RUN));
    let (asked, deliveries) = (binding.asked(), binding.deliveries());
    drop(binding);
    let mut run = stored_run(&fixture, RUN);
    let states = [
        fixture.stored(TERMINAL_ROW, terminal_for(RUN))["state"].take(),
        fixture.stored(SESSION_ROW, session_for(RUN))["status"].take(),
    ];
    fixture.teardown();
    assert_eq!(run["status"], json!("error"));
    assert_eq!(run["error"], with_output(REFUSAL));
    assert_eq!(run["result"], result_with_slot(&run, "synthetic output"));
    assert_eq!(run["pending_terminal_action"], Value::Null);
    assert_eq!(run["tool_calls_count"], json!(3));
    assert_eq!(run["turns_used"], json!(4));
    let counted = json!({"violation_count": 5, "violation_count_truncated": true});
    // The attempt the intent was for stays named beside it.
    run["resume_metadata_json"]
        .as_object_mut()
        .expect("run metadata")
        .remove("terminal_intent_attempt");
    assert_eq!(run["resume_metadata_json"], sandboxed(&counted));
    assert_eq!(states, [json!("exited"), json!("expired")]);
    assert_eq!(outcome, Ok(()));
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    assert_eq!(asked, [RUN]);
    assert_eq!(deliveries, [failed_delivery()]);
}

/// Stopping the agent ends the hook call that asked, which drops the future.
#[test]
fn a_dropped_call_still_ends_the_run() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let terminal = Arc::new(HeldTerminal::live());
    let binding = Binding::new(&fixture, [on(&terminal)]);
    let (stopping, delivered) = runtime().block_on(async {
        let stopping = tokio::select! {
            _ = binding.fail(RUN) => false,
            stopping = happened(&terminal.stopping) => stopping,
        };
        // The select has dropped the call.
        terminal.go_on.notify_one();
        (stopping, happened(&binding.delivery.delivered).await)
    });
    let deliveries = binding.deliveries();
    drop(binding);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(stopping, "the call answered before its terminal stopped");
    assert!(delivered, "the ending did not outlive its call");
    assert_eq!(run["status"], json!("error"));
    assert_eq!(run["error"], with_output(REFUSAL));
    assert_eq!(terminal.inner.effects(), ["capture", "stop"]);
    assert_eq!(deliveries, [failed_delivery()]);
}

/// The agent can be refused again while its run is ending, and after it ended.
#[test]
fn a_repeated_call_changes_nothing() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let terminal = Arc::new(HeldTerminal::live());
    let late_terminal = Arc::new(FakeTerminal::live());
    let binding = Binding::new(&fixture, [on(&terminal), on(&late_terminal)]);
    let runtime = runtime();
    let (first, (stopping, repeat)) = runtime.block_on(async {
        tokio::join!(binding.fail(RUN), async {
            let stopping = happened(&terminal.stopping).await;
            let repeat = tokio::time::timeout(Duration::from_secs(5), binding.fail(RUN)).await;
            terminal.go_on.notify_one();
            (stopping, repeat)
        })
    });
    let asked = binding.asked();
    let ended = stored_run(&fixture, RUN);
    let late = runtime.block_on(binding.fail(RUN));
    let deliveries = binding.deliveries();
    drop(binding);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(stopping, "the first call never stopped the terminal");
    assert_eq!(repeat, Ok(Ok(())), "the repeat waited for the first call");
    assert_eq!(asked, [RUN], "the repeat started a second ending");
    assert_eq!([first, late], [Ok(()), Ok(())]);
    assert_eq!(ended["status"], json!("error"));
    assert_eq!(after, ended);
    assert!(late_terminal.effects().is_empty());
    assert_eq!(deliveries, [failed_delivery()]);
}

/// The next identical refusal asks again (`docs/port/record.md`, the binder requirement).
#[test]
fn a_failed_ending_is_tried_again_by_the_next_call() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let stuck = Arc::new(FakeTerminal {
        stop: StopReply::Fails,
        ..FakeTerminal::live()
    });
    let terminal = Arc::new(FakeTerminal::live());
    let replies = [Reply::Fails, Reply::Panics, on(&stuck), on(&terminal)];
    let binding = Binding::new(&fixture, replies);
    let runtime = runtime();
    let failures = runtime.block_on(async {
        [
            binding.fail(RUN).await,
            binding.fail(RUN).await,
            binding.fail(RUN).await,
        ]
    });
    let early_deliveries = binding.deliveries();
    let active = stored_run(&fixture, RUN);
    let outcome = runtime.block_on(binding.fail(RUN));
    let deliveries = binding.deliveries();
    drop(binding);
    let ended = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(failures, [UNAVAILABLE; 3]);
    assert!(early_deliveries.is_empty(), "{early_deliveries:?}");
    assert_eq!(active["status"], json!("running"));
    assert_eq!(active["pending_terminal_action"], json!("fail"));
    assert_eq!(active["pending_terminal_reason"], json!(REFUSAL));
    assert_eq!(outcome, Ok(()));
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    assert_eq!(ended["status"], json!("error"));
    assert_eq!(deliveries, [failed_delivery()]);
}

/// Every host call names the attempt the run held when its ending was admitted.
#[test]
fn every_host_call_is_bound_to_the_runs_attempt() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.change_binding(&format!(
        "UPDATE terminals SET attempt_generation = 7 WHERE id = '{}'",
        terminal_for(RUN)
    ));
    let terminal = Arc::new(FakeTerminal::holding(7, None));
    let binding = Binding::new(&fixture, [on(&terminal)]);
    let outcome = runtime().block_on(binding.fail(RUN));
    drop(binding);
    fixture.teardown();
    assert_eq!(outcome, Ok(()));
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    for (call, bound) in terminal.calls() {
        let bound = bound.map(|bound| (bound.terminal_id, bound.attempt_generation));
        assert_eq!(bound, Some((terminal_for(RUN), 7)), "{call}");
    }
}

/// The terminal must be the one the run names, on the host's machine and owned by the run.
/// Otherwise no host is called and no intent is stored.
#[test]
fn a_terminal_that_is_not_the_runs_own_is_never_touched() {
    let other_machine = "60000000-0000-0000-0000-000000000002";
    let terminal_row = terminal_for(RUN);
    let cases = [
        (
            "owned by no run",
            vec![format!(
                "UPDATE terminals SET agent_run_id = NULL WHERE id = '{terminal_row}'"
            )],
            true,
        ),
        (
            "on another machine",
            vec![
                format!(
                    "INSERT INTO machines (id, hostname, owner_user_id) VALUES
                       ('{other_machine}', 'other', '50000000-0000-0000-0000-000000000001')"
                ),
                format!(
                    "UPDATE terminals SET machine_id = '{other_machine}'
                     WHERE id = '{terminal_row}'"
                ),
            ],
            true,
        ),
        (
            "no longer the run's",
            vec![format!(
                "UPDATE agent_runs SET terminal_id = NULL WHERE id = '{RUN}'"
            )],
            true,
        ),
        ("appeared after the facts", Vec::new(), false),
    ]
    .map(|(case, statements, named)| {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.seed_terminal(RUN, "live");
        for statement in &statements {
            fixture.change_binding(statement);
        }
        let before = stored_run(&fixture, RUN);
        let terminal = Arc::new(FakeTerminal::live());
        let reply = if named {
            on(&terminal)
        } else {
            Reply::Terminal(None)
        };
        let binding = Binding::new(&fixture, [reply]);
        let outcome = runtime().block_on(binding.fail(RUN));
        let deliveries = binding.deliveries();
        drop(binding);
        let after = stored_run(&fixture, RUN);
        fixture.teardown();
        (case, outcome, terminal.calls(), deliveries, before, after)
    });
    for (case, outcome, calls, deliveries, before, after) in cases {
        assert_eq!(outcome, UNAVAILABLE, "{case}");
        assert!(calls.is_empty(), "{case}: {calls:?}");
        assert!(deliveries.is_empty(), "{case}: {deliveries:?}");
        assert_eq!(after, before, "{case}");
    }
}

/// The run or its terminal's attempt is replaced while the ending is at work. The replacement
/// keeps running and keeps no intent that a later reconciliation could carry out on it.
#[test]
fn a_replacement_is_not_ended_and_keeps_no_intent() {
    let restarted =
        format!("UPDATE agent_runs SET started_at = to_timestamp(99) WHERE id = '{RUN}'");
    let respawned = format!(
        "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
        terminal_for(RUN)
    );
    let cases = [
        (
            "run restarted",
            Some(("capture", restarted)),
            None,
            &["capture"][..],
        ),
        ("host holds the next attempt", None, Some(0), &[][..]),
        (
            "attempt replaced after the stop",
            Some(("stop", respawned)),
            None,
            &["capture", "stop"][..],
        ),
    ]
    .map(|(case, rival, respawn_at, effects)| {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.seed_terminal(RUN, "live");
        let mut terminal = FakeTerminal::holding(1, respawn_at);
        if let Some((during, statement)) = rival {
            terminal = terminal.meanwhile(&fixture, during, statement);
        }
        let terminal = Arc::new(terminal);
        let binding = Binding::new(&fixture, [on(&terminal)]);
        let outcome = runtime().block_on(binding.fail(RUN));
        let deliveries = binding.deliveries();
        drop(binding);
        let run = stored_run(&fixture, RUN);
        fixture.teardown();
        (case, outcome, terminal.effects(), effects, deliveries, run)
    });
    for (case, outcome, seen, effects, deliveries, run) in cases {
        assert_eq!(outcome, UNAVAILABLE, "{case}");
        assert_eq!(seen, effects, "{case}");
        assert!(deliveries.is_empty(), "{case}: {deliveries:?}");
        assert_eq!(run["status"], json!("running"), "{case}");
        for field in [
            "pending_terminal_action",
            "pending_terminal_reason",
            "termination_requested_at",
        ] {
            assert_eq!(run[field], Value::Null, "{case}: {field}");
        }
    }
}

/// A run whose spawn is still in doubt ends without a host call when its terminal is not
/// proven to be the run's own, and the terminal row keeps its state.
#[test]
fn an_unproven_terminal_in_doubt_is_left_alone_while_its_run_ends() {
    let fixture = Fixture::new();
    fixture.seed_run(HELD_RUN, "running", None);
    fixture.seed_terminal(HELD_RUN, "pending");
    fixture.change_binding(&format!(
        "UPDATE terminals SET agent_run_id = NULL WHERE id = '{}'",
        terminal_for(HELD_RUN)
    ));
    let in_doubt = fixture.stored(TERMINAL_ROW, terminal_for(HELD_RUN));
    let terminal = Arc::new(FakeTerminal::live());
    let binding = Binding::new(&fixture, [on(&terminal)]);
    let outcome = runtime().block_on(binding.fail(HELD_RUN));
    drop(binding);
    let run = stored_run(&fixture, HELD_RUN);
    let after = fixture.stored(TERMINAL_ROW, terminal_for(HELD_RUN));
    fixture.teardown();
    assert_eq!(outcome, Ok(()));
    assert_eq!(run["status"], json!("error"));
    assert_eq!(run["error"], json!(REFUSAL));
    assert!(terminal.calls().is_empty(), "{:?}", terminal.calls());
    assert_eq!(after, in_doubt);
}

/// The host finds no terminal for a run whose spawn is still in doubt.
#[test]
fn a_blocked_run_without_a_terminal_ends() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_run(HELD_RUN, "running", None);
    fixture.seed_terminal(HELD_RUN, "pending");
    let in_doubt = fixture.stored(TERMINAL_ROW, terminal_for(HELD_RUN));
    let none = || Reply::Terminal(None);
    let binding = Binding::new(&fixture, [none(), none(), none()]);
    let outcomes = runtime().block_on(async {
        [
            binding.fail(RUN).await,
            binding.fail(RUN).await,
            binding.fail(HELD_RUN).await,
        ]
    });
    let handed_off: Vec<_> = binding
        .deliveries()
        .into_iter()
        .map(|delivery| delivery.handoff)
        .collect();
    drop(binding);
    let run = stored_run(&fixture, RUN);
    let held_run = stored_run(&fixture, HELD_RUN);
    let held_terminal = fixture.stored(TERMINAL_ROW, terminal_for(HELD_RUN));
    fixture.teardown();
    assert_eq!(outcomes, [const { Ok(()) }; 3]);
    for run in [&run, &held_run] {
        assert_eq!(run["status"], json!("error"));
        assert_eq!(run["error"], json!(REFUSAL));
        assert_eq!(run["result"], json!(STORED_RESULT));
        assert_eq!(run["pending_terminal_action"], Value::Null);
    }
    assert_eq!(held_terminal, in_doubt);
    assert_eq!(
        handed_off,
        [RUN, HELD_RUN].map(|run_id| existing_delivery(run_id, "error", "failed").handoff)
    );
}

#[test]
fn a_run_that_cannot_be_ended_is_reported() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "queued", None);
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let missing = Uuid::from_u128(499);
    let replies = [
        on(&terminal),
        Reply::Terminal(None),
        on(&terminal),
        Reply::Terminal(None),
    ];
    let binding = Binding::new(&fixture, replies);
    let outcomes = runtime().block_on(async {
        [
            binding.ending.fail("not-a-run-id", REFUSAL).await,
            binding.fail(RUN).await,
            binding.fail(RUN).await,
            binding.fail(missing).await,
            binding.fail(missing).await,
        ]
    });
    let (asked, deliveries) = (binding.asked(), binding.deliveries());
    drop(binding);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(outcomes, [UNAVAILABLE; 5]);
    assert_eq!(asked, [RUN, RUN, missing, missing]);
    assert!(terminal.effects().is_empty());
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(after, before);
}

#[test]
fn a_binding_without_fence_authority_stops_nothing() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let pool = fixture.pool("gobby-gdaemon-blocked-run-unarmed");
    let replies = [on(&terminal), Reply::Terminal(None)];
    let binding = Binding::on_pool(&fixture, pool, replies);
    let outcomes = runtime().block_on(async { [binding.fail(RUN).await, binding.fail(RUN).await] });
    let deliveries = binding.deliveries();
    drop(binding);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(outcomes, [UNAVAILABLE; 2]);
    assert!(terminal.effects().is_empty());
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(after, before);
}

/// Another ending took the capture or ended the run first, and hands it off itself.
#[test]
fn another_writers_ending_is_left_to_it() {
    let rival_capture = format!(
        "UPDATE agent_runs SET result = '{RIVAL_SLOT}', capture_id = '{CAPTURE_ID}',
             capture_revision = 1
         WHERE id = '{RUN}'"
    );
    let rival_ending = format!(
        "UPDATE agent_runs SET status = 'success', completed_at = to_timestamp(43)
         WHERE id = '{RUN}'"
    );
    let cases = [
        ("capture", rival_capture, &["capture"][..], "running"),
        ("capture", rival_ending, &["capture"][..], "success"),
    ]
    .map(|(during, statement, effects, status)| {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.seed_terminal(RUN, "live");
        let terminal = Arc::new(FakeTerminal::live().meanwhile(&fixture, during, statement));
        let binding = Binding::new(&fixture, [on(&terminal)]);
        let outcome = runtime().block_on(binding.fail(RUN));
        let deliveries = binding.deliveries();
        drop(binding);
        let run = stored_run(&fixture, RUN);
        fixture.teardown();
        (
            outcome,
            terminal.effects(),
            deliveries,
            run,
            effects,
            status,
        )
    });
    for (outcome, seen, deliveries, run, effects, status) in cases {
        assert_eq!(seen, effects);
        assert_eq!(outcome, Ok(()));
        assert!(deliveries.is_empty(), "{deliveries:?}");
        assert_eq!(run["status"], json!(status));
    }
}

/// The claim of a run without any terminal is released before its waiters hear of the ending,
/// and the cleanup comes last. The sandbox goes only when no terminal was left to stop
/// (`src/gobby/mcp_proxy/tools/agent_cancellation.py:295-338`).
#[test]
fn an_ending_is_followed_by_recovery_hand_off_and_cleanup_in_that_order() {
    let unowned = format!(
        "UPDATE terminals SET agent_run_id = NULL WHERE id = '{}'",
        terminal_for(HELD_RUN)
    );
    let cleaned = |run_id, reap_sandbox| After::CleanedUp {
        run_id,
        reap_sandbox,
    };
    let cases = [
        (
            "live terminal",
            RUN,
            Some("live"),
            vec![After::HandedOff, cleaned(RUN, false)],
        ),
        (
            "exited terminal",
            RUN,
            Some("exited"),
            vec![After::HandedOff, cleaned(RUN, true)],
        ),
        (
            "no terminal",
            RUN,
            None,
            vec![
                After::ClaimRecovered(RUN),
                After::HandedOff,
                cleaned(RUN, true),
            ],
        ),
        (
            "unproven terminal in doubt",
            HELD_RUN,
            Some("pending"),
            vec![After::HandedOff, cleaned(HELD_RUN, false)],
        ),
    ]
    .map(|(case, run_id, state, expected)| {
        let fixture = Fixture::new();
        fixture.seed_run(run_id, "running", None);
        if let Some(state) = state {
            fixture.seed_terminal(run_id, state);
        }
        if run_id == HELD_RUN {
            fixture.change_binding(&unowned);
        }
        let terminal = Arc::new(FakeTerminal::live());
        if state == Some("exited") {
            terminal.leave();
        }
        let reply = match state {
            Some(_) => on(&terminal),
            None => Reply::Terminal(None),
        };
        let binding = Binding::new(&fixture, [reply]);
        let outcome = runtime().block_on(binding.fail(run_id));
        let after = binding.after();
        drop(binding);
        fixture.teardown();
        (case, outcome, after, expected)
    });
    for (case, outcome, after, expected) in cases {
        assert_eq!(outcome, Ok(()), "{case}");
        assert_eq!(after, expected, "{case}");
    }
}

/// A run that another writer ended is still cleaned up, and its sandbox is left to that writer.
/// Nothing follows an ending that failed, or a run that is still active because the other writer
/// has stored only its capture or its intent.
#[test]
fn only_an_ended_run_is_cleaned_up_when_this_call_did_not_end_it() {
    let ended = format!(
        "UPDATE agent_runs SET status = 'success', completed_at = to_timestamp(43)
         WHERE id = '{RUN}'"
    );
    let captured = format!(
        "UPDATE agent_runs SET result = '{RIVAL_SLOT}', capture_id = '{CAPTURE_ID}',
             capture_revision = 1
         WHERE id = '{RUN}'"
    );
    let requested = format!(
        "UPDATE agent_runs SET termination_requested_at = to_timestamp(99)
         WHERE id = '{RUN}' AND capture_id IS NOT NULL"
    );
    let meanwhile = |statement: String| {
        move |fixture: &Fixture| {
            on(&Arc::new(FakeTerminal::live().meanwhile(
                fixture,
                "capture",
                statement.clone(),
            )))
        }
    };
    // The stop holds the run's row, so this terminal is gone by then, and the other writer comes
    // at the presence check that follows the stored capture.
    let requested_after_capture = move |fixture: &Fixture| {
        let url = fixture.database.url().to_owned();
        let statement = requested.clone();
        let gone = FakeTerminal {
            gone_after_capture: true,
            ..FakeTerminal::live()
        };
        on(&Arc::new(gone.hooked("present", move || {
            // The blocking client cannot run on a runtime thread.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        connect_readwrite_without_grant(&url)
                            .expect("rival connection")
                            .execute(&statement, &[])
                            .expect("rival write")
                    })
                    .join()
                    .expect("rival writer");
            });
        })))
    };
    let live = |_: &Fixture| on(&Arc::new(FakeTerminal::live()));
    let stuck = |_: &Fixture| {
        on(&Arc::new(FakeTerminal {
            stop: StopReply::Fails,
            ..FakeTerminal::live()
        }))
    };
    let before = ended.clone();
    let end_first = move |fixture: &Fixture| {
        fixture.change_binding(&before);
        on(&Arc::new(FakeTerminal::live()))
    };
    let cleaned = vec![After::CleanedUp {
        run_id: RUN,
        reap_sandbox: false,
    }];
    type Case<'a> = (
        &'a str,
        &'a str,
        Box<dyn Fn(&Fixture) -> Reply + 'a>,
        Result<(), DriverError>,
        Vec<After>,
    );
    let cases: [Case<'_>; 7] = [
        (
            "ended before the call",
            "running",
            Box::new(end_first),
            Ok(()),
            cleaned.clone(),
        ),
        (
            "ended meanwhile",
            "running",
            Box::new(meanwhile(ended)),
            Ok(()),
            cleaned,
        ),
        (
            "captured meanwhile",
            "running",
            Box::new(meanwhile(captured)),
            Ok(()),
            Vec::new(),
        ),
        (
            "requested meanwhile",
            "running",
            Box::new(requested_after_capture),
            Ok(()),
            Vec::new(),
        ),
        ("queued", "queued", Box::new(live), UNAVAILABLE, Vec::new()),
        (
            "no facts",
            "running",
            Box::new(|_| Reply::Fails),
            UNAVAILABLE,
            Vec::new(),
        ),
        (
            "stop failed",
            "running",
            Box::new(stuck),
            UNAVAILABLE,
            Vec::new(),
        ),
    ];
    let results = cases.map(|(case, status, reply, outcome, expected)| {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, status, None);
        fixture.seed_terminal(RUN, "live");
        let reply = reply(&fixture);
        let binding = Binding::new(&fixture, [reply]);
        let seen = runtime().block_on(binding.fail(RUN));
        let after = binding.after();
        drop(binding);
        fixture.teardown();
        (case, seen, outcome, after, expected)
    });
    for (case, seen, outcome, after, expected) in results {
        assert_eq!(seen, outcome, "{case}");
        assert_eq!(after, expected, "{case}");
    }
}

/// An ending that was cut short leaves its intent to the retry pass, which ends the attempt the
/// run was refused on and withdraws the intent from a later one.
#[test]
fn a_retry_ends_only_the_attempt_the_intent_was_stored_for() {
    let respawned = format!(
        "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
        terminal_for(RUN)
    );
    let start_at = |seconds: u32| {
        format!("UPDATE agent_runs SET started_at = to_timestamp({seconds}) WHERE id = '{RUN}'")
    };
    // A run whose start was not recorded yet is still on the same attempt once it is.
    let cases = [
        ("same attempt", true, None, false),
        ("run started", false, Some(start_at(98)), false),
        ("terminal respawned", true, Some(respawned), true),
        ("run restarted", true, Some(start_at(99)), true),
    ]
    .map(|(case, started, change, replaced)| {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.seed_terminal(RUN, "live");
        if started {
            fixture.change_binding(&start_at(98));
        }
        let stuck = Arc::new(FakeTerminal {
            stop: StopReply::Fails,
            ..FakeTerminal::live()
        });
        let binding = Binding::new(&fixture, [on(&stuck)]);
        let cut_short = runtime().block_on(binding.fail(RUN));
        drop(binding);
        if let Some(statement) = &change {
            fixture.change_binding(statement);
        }
        let selected = candidates(&fixture, 10);
        let terminal = FakeTerminal::live();
        let (outcome, deliveries) = retry(&fixture, &terminal, &selected[0], [0, 0], false);
        let run = stored_run(&fixture, RUN);
        fixture.teardown();
        assert_eq!(cut_short, UNAVAILABLE, "{case}");
        assert_eq!(selected.len(), 1, "{case}");
        assert_eq!(selected[0].action, Some(TerminalAction::Fail), "{case}");
        (case, replaced, outcome, terminal.calls(), deliveries, run)
    });
    for (case, replaced, outcome, calls, deliveries, run) in cases {
        for field in [
            "pending_terminal_action",
            "pending_terminal_reason",
            "termination_requested_at",
        ] {
            assert!(!replaced || run[field].is_null(), "{case}: {field}");
        }
        if replaced {
            assert_done(&outcome, &None);
            assert_eq!(run["status"], json!("running"), "{case}");
            assert!(calls.is_empty(), "{case}: {calls:?}");
            assert!(deliveries.is_empty(), "{case}: {deliveries:?}");
        } else {
            assert!(
                matches!(&outcome, Ok(Some(ended)) if ended.ended_here),
                "{case}"
            );
            assert_eq!(run["status"], json!("error"), "{case}");
            assert_eq!(deliveries, [failed_delivery()], "{case}");
        }
    }
}

/// The retry stops the attempt it admitted. An attempt that takes its place before the ending
/// is stored is not ended, and the next pass withdraws the intent.
#[test]
fn a_retry_does_not_end_an_attempt_that_appears_during_its_stop() {
    let respawned = format!(
        "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
        terminal_for(RUN)
    );
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let stuck = Arc::new(FakeTerminal {
        stop: StopReply::Fails,
        ..FakeTerminal::live()
    });
    let binding = Binding::new(&fixture, [on(&stuck)]);
    let cut_short = runtime().block_on(binding.fail(RUN));
    drop(binding);
    let replaced = FakeTerminal::live().meanwhile(&fixture, "stop", respawned);
    let successor = FakeTerminal::live();
    let passes = [&replaced, &successor].map(|terminal| {
        let selected = candidates(&fixture, 10);
        let (outcome, deliveries) = retry(&fixture, terminal, &selected[0], [0, 0], false);
        (outcome, deliveries, stored_run(&fixture, RUN))
    });
    let state = fixture.stored(TERMINAL_ROW, terminal_for(RUN))["state"].take();
    fixture.teardown();
    assert_eq!(cut_short, UNAVAILABLE);
    assert_eq!(replaced.effects().last(), Some(&"stop"));
    assert!(successor.calls().is_empty(), "{:?}", successor.calls());
    assert_eq!(state, json!("live"));
    let intents = passes.map(|(outcome, deliveries, mut run)| {
        assert_done(&outcome, &None);
        assert!(deliveries.is_empty(), "{deliveries:?}");
        assert_eq!(run["status"], json!("running"));
        run["pending_terminal_action"].take()
    });
    assert_eq!(intents, [json!("fail"), Value::Null]);
}
