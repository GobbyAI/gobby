//! How long an ending lives, and what it logs: the daemon owns it, shutdown closes its admission
//! and waits for it until a deadline, and an overdue one is left to the next start
//! (`src/gobby/agents/terminal_delivery.py:98-110`, `:317-332`,
//! `src/gobby/runner_lifecycle_shutdown.py:461-482`).

use std::fmt::Write as _;

use tokio::time::Instant;

use super::*;

const FAILED: &str = "Terminal enforcement cleanup failed for agent run";
const OVERDUE: &str = "Detached overdue agent run endings";

/// Every gobby event's fields as one line of text.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

struct Fields<'a>(&'a mut String);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for Lines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target().starts_with("gobby") {
            let mut text = String::new();
            event.record(&mut Fields(&mut text));
            self.0.lock().expect("captured log").push(text);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

impl Lines {
    fn with(&self, message: &str) -> Vec<String> {
        let lines = self.0.lock().expect("captured log");
        lines
            .iter()
            .filter(|line| line.contains(message))
            .cloned()
            .collect()
    }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// Each failed attempt logs one line, as
/// `src/gobby/workflows/engine/enforcement_checks.py:313-318` does. It names the run and a fixed
/// failure kind, and nothing of the refusal.
#[test]
fn every_failed_ending_logs_its_run_and_kind() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let binding = Binding::new(&fixture, [Reply::Fails, Reply::Fails]);
    let lines = Lines::default();
    let capture = tracing::subscriber::set_default(lines.clone());
    let outcomes = runtime().block_on(async { [binding.fail(RUN).await, binding.fail(RUN).await] });
    drop(capture);
    drop(binding);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(outcomes, [UNAVAILABLE; 2]);
    assert_eq!(run["status"], json!("running"));
    let failed = lines.with(FAILED);
    assert_eq!(failed.len(), 2, "one line for each attempt: {failed:?}");
    for line in &failed {
        assert!(line.contains(&RUN.to_string()), "{line}");
        assert!(line.contains("facts"), "{line}");
    }
    assert!(lines.with(REFUSAL).is_empty(), "a line carries the refusal");
}

/// The hook call that asked is gone, and the daemon still waits for the ending it owns.
#[test]
fn the_drain_waits_for_an_ending_whose_call_was_dropped() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let terminal = Arc::new(HeldTerminal::live());
    let binding = Binding::new(&fixture, [on(&terminal)]);
    let (stopping, waited) = runtime().block_on(async {
        let stopping = tokio::select! {
            _ = binding.fail(RUN) => false,
            stopping = happened(&terminal.stopping) => stopping,
        };
        // The select has dropped the call.
        let drain = binding.ending.drain_until(soon());
        tokio::pin!(drain);
        let waited = tokio::time::timeout(Duration::from_millis(100), &mut drain)
            .await
            .is_err();
        terminal.go_on.notify_one();
        if waited {
            drain.await;
        }
        (stopping, waited)
    });
    let deliveries = binding.deliveries();
    drop(binding);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(stopping, "the call answered before its terminal stopped");
    assert!(waited, "the drain left an ending at work");
    assert_eq!(run["status"], json!("error"));
    assert_eq!(run["error"], with_output(REFUSAL));
    assert_eq!(deliveries, [failed_delivery()]);
}

/// A refusal that arrives once admission is closed still refuses. Its run is left alone, and the
/// failure is logged (`src/gobby/mcp_proxy/tools/agent_cancellation.py:331-337`).
#[test]
fn a_refusal_after_the_drain_leaves_its_run_active() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let terminal = Arc::new(FakeTerminal::live());
    let binding = Binding::new(&fixture, [on(&terminal)]);
    let lines = Lines::default();
    let capture = tracing::subscriber::set_default(lines.clone());
    let outcomes = runtime().block_on(async {
        binding.ending.drain_until(soon()).await;
        [binding.fail(RUN).await, binding.fail(RUN).await]
    });
    drop(capture);
    let asked = binding.asked();
    drop(binding);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(outcomes, [UNAVAILABLE; 2], "a closed ender admits nothing");
    assert!(asked.is_empty(), "the host was asked: {asked:?}");
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], Value::Null);
    assert!(terminal.effects().is_empty());
    let failed = lines.with(FAILED);
    assert_eq!(failed.len(), 2, "one line for each refusal: {failed:?}");
    assert!(
        failed.iter().all(|line| line.contains("shutdown")),
        "{failed:?}"
    );
}

/// An ending cut off at the deadline is named in the log and keeps its stored intent, which the
/// retry pass of the next start carries out.
#[test]
fn an_overdue_ending_keeps_its_intent_for_the_next_start() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let held = Arc::new(HeldTerminal::live());
    let binding = Binding::new(&fixture, [on(&held)]);
    let lines = Lines::default();
    let capture = tracing::subscriber::set_default(lines.clone());
    let ((outcome, answered), (stopping, drained)) = runtime().block_on(async {
        tokio::join!(
            async {
                let outcome = binding.fail(RUN).await;
                (outcome, Instant::now())
            },
            async {
                let stopping = happened(&held.stopping).await;
                let deadline = Instant::now() + Duration::from_millis(50);
                binding.ending.drain_until(deadline).await;
                (stopping, Instant::now())
            }
        )
    });
    // Without the cut-off the held stop answers only at the host's own, longer deadline.
    let cut_off_after = answered.saturating_duration_since(drained);
    drop(capture);
    let early_deliveries = binding.deliveries();
    drop(binding);
    let cut_off = stored_run(&fixture, RUN);
    let candidates = candidates(&fixture, 10);
    let terminal = FakeTerminal::live();
    let retried = candidates
        .first()
        .map(|candidate| retry(&fixture, &terminal, candidate, [3, 4], false));
    let ended = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(stopping, "the ending never stopped the terminal");
    assert_eq!(outcome, UNAVAILABLE);
    assert!(
        cut_off_after < Duration::from_secs(1),
        "the overdue ending was not cut off: {cut_off_after:?}"
    );
    let overdue = lines.with(OVERDUE);
    assert_eq!(overdue.len(), 1, "{overdue:?}");
    assert!(overdue[0].contains(&RUN.to_string()), "{overdue:?}");
    assert!(held.inner.effects().iter().all(|effect| *effect != "stop"));
    assert!(early_deliveries.is_empty(), "{early_deliveries:?}");
    assert_eq!(cut_off["status"], json!("running"));
    assert_eq!(cut_off["pending_terminal_action"], json!("fail"));
    assert_eq!(cut_off["pending_terminal_reason"], json!(REFUSAL));
    assert_eq!(candidates.len(), 1, "{candidates:?}");
    let (_, deliveries) = retried.expect("the retry pass selects the run");
    assert_eq!(ended["status"], json!("error"));
    assert_eq!(deliveries, [failed_delivery()]);
}
