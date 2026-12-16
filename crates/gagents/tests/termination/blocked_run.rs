//! Ending a run on its third identical refusal, as
//! `src/gobby/workflows/engine/enforcement_checks.py:285-318` does.

use std::collections::VecDeque;

use gobby_agents::blocked_run::{BlockedRunEnding, BlockedRunFacts, BlockedRunHost};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement::RunTermination as _;
use tokio::sync::Notify;

use super::*;

const REFUSAL: &str = "synthetic third identical refusal";
const UNAVAILABLE: Result<(), DriverError> = Err(DriverError::SeamUnavailable);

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

/// Answers each question about a run with the next reply.
struct Host {
    replies: Mutex<VecDeque<Reply>>,
    asked: Mutex<Vec<Uuid>>,
}

impl BlockedRunHost for Host {
    fn facts(&self, run_id: Uuid) -> BoxFut<'_, Result<BlockedRunFacts, EffectFailure>> {
        Box::pin(async move {
            self.asked.lock().expect("question recorder").push(run_id);
            let reply = self.replies.lock().expect("host replies").pop_front();
            match reply {
                Some(Reply::Terminal(terminal)) => Ok(BlockedRunFacts {
                    terminal,
                    counters: [3, 4],
                    sandbox_violations: Some(COUNTED),
                    held_terminals: vec![terminal_for(HELD_RUN)],
                }),
                Some(Reply::Fails) | None => Err(host_failure()),
                Some(Reply::Panics) => panic!("synthetic host panic"),
            }
        })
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
}

impl CompletionDelivery for Announced {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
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
        let host = Arc::new(Host {
            replies: Mutex::new(replies.into_iter().collect()),
            asked: Mutex::new(Vec::new()),
        });
        let delivery = Arc::new(Announced {
            recorder: Recorder::new(fixture, RUN, false),
            delivered: Notify::new(),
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
    let run = stored_run(&fixture, RUN);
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
    assert_eq!(outcomes, [Ok(()); 3]);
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
        ("stop", rival_ending, &["capture", "stop"][..], "success"),
    ]
    .map(|(during, statement, effects, status)| {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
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
