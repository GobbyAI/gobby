//! Dormant delivery loop for durable coordination waits.

use std::collections::{BTreeSet, HashMap};
use std::future::{Future, pending};
use std::pin::pin;
use std::time::Duration;

use gobby_core::postgres_pool::{NotificationListener, Pool};
use tokio::time::{Instant, sleep, sleep_until};
use uuid::Uuid;

use super::{CoordinationWait, CoordinationWaits, WaitOutcome};
use crate::messaging::Mailbox;

const CHANNEL: &str = "gobby_coordination_wait";
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const DELIVERY_RETRY: Duration = Duration::from_secs(5);

/// Persisted routing and outcome data for one terminal wait.
pub struct CoordinationDelivery {
    pub waiter: Uuid,
    pub owner: Uuid,
    pub wait: CoordinationWait,
}

impl CoordinationDelivery {
    /// Deliver the completion notice to the waiter bound to the worker's trusted
    /// machine. True once the notice is durable, which lets the worker acknowledge
    /// the wait; a refused binding or a mailbox error leaves it pending for retry.
    pub async fn deliver(self, mailbox: &Mailbox, machine: Uuid) -> bool {
        match mailbox
            .deliver_coordination_completion(&self.wait.id, self.waiter, machine)
            .await
        {
            Ok(durable) => durable,
            Err(error) => {
                tracing::warn!(
                    target: "gobby",
                    waiter = %self.waiter,
                    error_class = error.class().as_str(),
                    "Coordination notice delivery failed; the worker will retry"
                );
                false
            }
        }
    }
}

/// Run one worker for the trusted local machine until the future is dropped.
/// The wake effect returns true once protected delivery has acknowledged the wait.
pub async fn run<F, Fut>(pool: &Pool, machine: Uuid, wake: F)
where
    F: FnMut(CoordinationDelivery) -> Fut + Send,
    Fut: Future<Output = bool> + Send,
{
    run_until(pool, machine, wake, pending()).await;
}

/// Stop admitting work on shutdown, while finishing any delivery in progress.
pub async fn run_until<F, Fut>(
    pool: &Pool,
    machine: Uuid,
    wake: F,
    shutdown: impl Future<Output = ()>,
) where
    F: FnMut(CoordinationDelivery) -> Fut + Send,
    Fut: Future<Output = bool> + Send,
{
    let mut worker = Worker {
        waits: CoordinationWaits(pool),
        machine,
        wake,
        timers: Timers::default(),
    };
    let mut shutdown = pin!(shutdown);
    let rearmed = tokio::select! {
        biased;
        () = &mut shutdown => return,
        rearmed = worker.waits.rearm_lapsed(machine) => rearmed,
    };
    if let Err(error) = rearmed {
        // Delivery still starts. The lapsed waits then time out.
        tracing::warn!(target: "gobby.agents", %error, "Failed to re-arm lapsed coordination waits");
    }
    let mut reconnect = false;
    loop {
        let mut subscription = pin!(subscribe(pool, machine, reconnect));
        let connected = loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return,
                result = &mut subscription => break result,
                (id, action) = worker.timers.next() => worker.process(id, action).await,
            }
        };
        reconnect = true;
        let Some((mut listener, backlog)) = connected else {
            continue;
        };
        for id in backlog {
            tokio::select! {
                biased;
                () = &mut shutdown => return,
                () = std::future::ready(()) => {}
            }
            worker.hint(id).await;
        }
        loop {
            let event = tokio::select! {
                biased;
                () = &mut shutdown => return,
                event = async {
                    tokio::select! {
                        message = listener.recv() => Event::Notification(message),
                        (id, action) = worker.timers.next() => Event::Timer(id, action),
                    }
                } => event,
            };
            match event {
                Event::Notification(None) => break,
                Event::Notification(Some(notification)) => {
                    let id = notification.payload();
                    if Uuid::parse_str(id).is_ok() {
                        worker.hint(id.to_owned()).await;
                    }
                }
                Event::Timer(id, action) => worker.process(id, action).await,
            }
        }
    }
}

enum Event {
    Notification(Option<tokio_postgres::Notification>),
    Timer(String, Action),
}

async fn subscribe(
    pool: &Pool,
    machine: Uuid,
    reconnect: bool,
) -> Option<(NotificationListener, Vec<String>)> {
    if reconnect {
        sleep(RECONNECT_DELAY).await;
    }
    // The listener buffers commits made while the durable recovery query runs.
    let listener = pool.listen(CHANNEL).await.ok()?;
    let backlog = CoordinationWaits(pool).pending_ids(machine).await.ok()?;
    Some((listener, backlog))
}

struct Worker<'a, F> {
    waits: CoordinationWaits<'a>,
    machine: Uuid,
    wake: F,
    timers: Timers,
}

impl<F, Fut> Worker<'_, F>
where
    F: FnMut(CoordinationDelivery) -> Fut + Send,
    Fut: Future<Output = bool> + Send,
{
    async fn hint(&mut self, id: String) {
        if self
            .timers
            .by_id
            .get(&id)
            .is_some_and(|(_, action)| *action != Action::Deadline)
        {
            return;
        }
        self.timers.remove(&id);
        self.process(id, Action::Deadline).await;
    }

    async fn process(&mut self, id: String, action: Action) {
        if action == Action::RetryAcknowledgment {
            self.acknowledge(id).await;
            return;
        }
        match self.waits.refresh_delivery(&id, self.machine).await {
            Ok(Some(state)) if !state.delivered => {
                if state.delivery.wait.outcome == WaitOutcome::Waiting {
                    let remaining = (state.delivery.wait.expires_at - state.observed_at)
                        .to_std()
                        .unwrap_or_default();
                    self.timers.schedule(id, remaining, Action::Deadline);
                } else if (self.wake)(state.delivery).await {
                    self.acknowledge(id).await;
                } else {
                    self.timers.schedule(id, DELIVERY_RETRY, Action::RetryWake);
                }
            }
            Ok(_) => {}
            Err(_) => self.timers.schedule(id, DELIVERY_RETRY, Action::RetryWake),
        }
    }

    async fn acknowledge(&mut self, id: String) {
        // A transient write failure can be retried without dispatching another wake.
        if self.waits.mark_delivered(&id, self.machine).await.is_err() {
            self.timers
                .schedule(id, DELIVERY_RETRY, Action::RetryAcknowledgment);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Deadline,
    RetryWake,
    RetryAcknowledgment,
}

#[derive(Default)]
struct Timers {
    by_id: HashMap<String, (Instant, Action)>,
    by_time: BTreeSet<(Instant, String)>,
}

impl Timers {
    fn schedule(&mut self, id: String, after: Duration, action: Action) {
        self.remove(&id);
        let at = Instant::now() + after;
        self.by_time.insert((at, id.clone()));
        self.by_id.insert(id, (at, action));
    }

    fn remove(&mut self, id: &str) {
        if let Some((at, _)) = self.by_id.remove(id) {
            self.by_time.remove(&(at, id.to_owned()));
        }
    }

    async fn next(&mut self) -> (String, Action) {
        // await before removing anything so the select branches may cancel this wait.
        let Some((at, id)) = self.by_time.first() else {
            return pending().await;
        };
        sleep_until(*at).await;
        let id = id.clone();
        let (_, action) = self.by_id[&id];
        self.remove(&id);
        (id, action)
    }
}
