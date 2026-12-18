//! The in-process completion waiter, on a paused clock and without a database.

use std::collections::VecDeque;
use std::future::pending;
use std::sync::Mutex;
use std::time::Duration;

use gobby_agents::completion_wait::{
    CompletionRead, CompletionUnread, CompletionWaiter, DurableCompletion, WaitFailure,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

const COMPLETION: Uuid = Uuid::from_u128(701);
const OTHER: Uuid = Uuid::from_u128(702);

enum Step {
    Answer(DurableCompletion),
    Fail,
    Hang,
}

/// A durable row that answers one step per read, then stays pending.
struct Row {
    steps: Mutex<VecDeque<Step>>,
    started: Instant,
    read_at: Mutex<Vec<u64>>,
}

impl Row {
    fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            started: Instant::now(),
            read_at: Mutex::new(Vec::new()),
        }
    }

    fn pending() -> Self {
        Self::new([])
    }

    /// Whole seconds since the row was made.
    fn elapsed(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    fn read_at(&self) -> Vec<u64> {
        self.read_at.lock().expect("read times").clone()
    }
}

impl CompletionRead for Row {
    fn read(&self, completion_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        assert_eq!(completion_id, COMPLETION);
        self.read_at
            .lock()
            .expect("read times")
            .push(self.elapsed());
        let step = self.steps.lock().expect("row steps").pop_front();
        Box::pin(async move {
            match step {
                Some(Step::Answer(answer)) => Ok(answer),
                Some(Step::Fail) => Err(CompletionUnread),
                Some(Step::Hang) => pending().await,
                None => Ok(DurableCompletion::Pending),
            }
        })
    }
}

/// A row that is settled by the time the delivery is made, inside one read.
struct DeliveredDuringTheRead<'a>(&'a CompletionWaiter);

impl CompletionRead for DeliveredDuringTheRead<'_> {
    fn read(&self, completion_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async move {
            assert_eq!(self.0.notify(completion_id, &delivered()), 1);
            Ok(DurableCompletion::Settled(stored()))
        })
    }
}

fn delivered() -> Value {
    json!({"status": "incomplete", "run_id": COMPLETION, "dirty_paths": ["synthetic.txt"]})
}

fn stored() -> Value {
    json!({"status": "success", "run_id": COMPLETION})
}

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// Python: `src/gobby/events/completion_registry.py:222-254`.
#[tokio::test(start_paused = true)]
async fn wait_observes_delivery_before_or_after_registration() {
    let waiter = CompletionWaiter::default();

    // The delivery comes while the first read is still open, then between two reads.
    for first in [Step::Hang, Step::Answer(DurableCompletion::Pending)] {
        let row = Row::new([first]);
        let (result, released) = tokio::join!(waiter.wait(COMPLETION, None, &row), async {
            sleep(secs(1)).await;
            waiter.notify(COMPLETION, &delivered())
        });
        assert_eq!(result, Ok(delivered()));
        assert_eq!(released, 1);
        assert_eq!(row.elapsed(), 1);
        assert_eq!(row.read_at(), [0]);
    }

    // The delivery comes before the wait, which then finds the settled row.
    assert_eq!(waiter.notify(COMPLETION, &delivered()), 0);
    let row = Row::new([Step::Answer(DurableCompletion::Settled(stored()))]);
    assert_eq!(waiter.wait(COMPLETION, None, &row).await, Ok(stored()));
    assert_eq!(row.elapsed(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_delivery_made_during_a_read_wins_over_its_row() {
    let waiter = CompletionWaiter::default();
    let row = DeliveredDuringTheRead(&waiter);
    assert_eq!(waiter.wait(COMPLETION, None, &row).await, Ok(delivered()));
}

/// Nothing in this process delivers a run that Python ends.
#[tokio::test(start_paused = true)]
async fn wait_observes_python_settlement_on_recheck() {
    let waiter = CompletionWaiter::default();
    let row = Row::new([
        Step::Answer(DurableCompletion::Pending),
        Step::Answer(DurableCompletion::Pending),
        Step::Answer(DurableCompletion::Settled(stored())),
    ]);
    assert_eq!(waiter.wait(COMPLETION, None, &row).await, Ok(stored()));
    assert_eq!(row.read_at(), [0, 5, 10]);
    assert_eq!(row.elapsed(), 10);
}

#[tokio::test(start_paused = true)]
async fn wait_rejects_missing_and_unregisters_on_timeout() {
    let waiter = CompletionWaiter::default();

    let row = Row::new([Step::Answer(DurableCompletion::Missing)]);
    let result = waiter.wait(COMPLETION, Some(secs(60)), &row).await;
    assert_eq!(result, Err(WaitFailure::Missing));
    assert_eq!(row.elapsed(), 0);

    // The row goes away during the wait. Python never reads it again and waits for its timeout.
    let row = Row::new([
        Step::Answer(DurableCompletion::Pending),
        Step::Answer(DurableCompletion::Missing),
    ]);
    let result = waiter.wait(COMPLETION, Some(secs(60)), &row).await;
    assert_eq!(result, Err(WaitFailure::Missing));
    assert_eq!(row.elapsed(), 5);

    // The deadline holds between two reads and while a read is open.
    let row = Row::pending();
    let result = waiter.wait(COMPLETION, Some(secs(7)), &row).await;
    assert_eq!(result, Err(WaitFailure::TimedOut));
    assert_eq!(row.elapsed(), 7);
    assert_eq!(row.read_at(), [0, 5]);

    let row = Row::new([Step::Hang]);
    let result = waiter.wait(COMPLETION, Some(secs(3)), &row).await;
    assert_eq!(result, Err(WaitFailure::TimedOut));
    assert_eq!(row.elapsed(), 3);

    assert_eq!(waiter.notify(COMPLETION, &delivered()), 0);
}

/// Python loses the result when nobody subscribed, because the delivery evicts it before the
/// waiter runs (`src/gobby/events/completion_registry.py:222-254`, `:284-289`).
#[tokio::test(start_paused = true)]
async fn every_released_waiter_gets_the_result() {
    let waiter = CompletionWaiter::default();
    let row = Row::pending();
    let (first, second, released) = tokio::join!(
        waiter.wait(COMPLETION, None, &row),
        waiter.wait(COMPLETION, None, &row),
        async {
            sleep(secs(1)).await;
            let other = waiter.notify(OTHER, &stored());
            (other, waiter.notify(COMPLETION, &delivered()))
        }
    );
    assert_eq!(released, (0, 2));
    assert_eq!(first, Ok(delivered()));
    assert_eq!(second, Ok(delivered()));
    assert_eq!(waiter.notify(COMPLETION, &delivered()), 0);
}

/// Python's timeout removes the whole registration (`src/gobby/events/completion_registry.py:222-254`).
#[tokio::test(start_paused = true)]
async fn one_timeout_leaves_other_waiters_waiting() {
    let waiter = CompletionWaiter::default();
    let row = Row::pending();
    let (short, long, released) = tokio::join!(
        waiter.wait(COMPLETION, Some(secs(2)), &row),
        waiter.wait(COMPLETION, Some(secs(60)), &row),
        async {
            sleep(secs(3)).await;
            waiter.notify(COMPLETION, &delivered())
        }
    );
    assert_eq!(released, 1);
    assert_eq!(short, Err(WaitFailure::TimedOut));
    assert_eq!(long, Ok(delivered()));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_wait_leaves_no_waiter() {
    let waiter = CompletionWaiter::default();
    let row = Row::pending();
    let dropped = timeout(secs(1), waiter.wait(COMPLETION, None, &row)).await;
    assert!(dropped.is_err(), "{dropped:?}");
    assert_eq!(waiter.notify(COMPLETION, &delivered()), 0);
}

#[tokio::test(start_paused = true)]
async fn the_largest_timeout_does_not_overflow_the_clock() {
    let waiter = CompletionWaiter::default();
    let row = Row::pending();
    let (result, released) =
        tokio::join!(waiter.wait(COMPLETION, Some(Duration::MAX), &row), async {
            sleep(secs(1)).await;
            waiter.notify(COMPLETION, &delivered())
        });
    assert_eq!(result, Ok(delivered()));
    assert_eq!(released, 1);
}

#[tokio::test(start_paused = true)]
async fn a_failed_read_is_retried_until_the_deadline() {
    let waiter = CompletionWaiter::default();

    let row = Row::new([
        Step::Fail,
        Step::Answer(DurableCompletion::Settled(stored())),
    ]);
    let result = waiter.wait(COMPLETION, Some(secs(60)), &row).await;
    assert_eq!(result, Ok(stored()));
    assert_eq!(row.read_at(), [0, 5]);

    let row = Row::new([Step::Fail, Step::Fail, Step::Fail]);
    let result = waiter.wait(COMPLETION, Some(secs(12)), &row).await;
    assert_eq!(result, Err(WaitFailure::TimedOut));
    assert_eq!(row.read_at(), [0, 5, 10]);
    assert_eq!(row.elapsed(), 12);
}
