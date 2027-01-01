//! Bounded persistence for Native gateway evaluation failures.

use std::{
    collections::VecDeque,
    fmt,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};

use gobby_core::{
    config::exact_key_default,
    postgres_pool::{FenceCapture, Pool, TransactionError},
    session_variables::SessionVariableError,
};
use gobby_workflows::{
    engine::driver::DriverError,
    evidence::tool_errors::{OpenToolErrorIdentity, track_pre_dispatch_failure},
};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use tokio::{
    sync::{Notify, Semaphore, oneshot, watch},
    task::JoinSet,
    time::{Instant, timeout_at},
};
use uuid::Uuid;

pub(crate) const WRITERS_KEY: &str = "hooks.pre_dispatch_error_writers";
pub(crate) const QUEUE_CAPACITY_KEY: &str = "hooks.pre_dispatch_error_queue_capacity";
pub(crate) const DEADLINE_KEY: &str = "hooks.pre_dispatch_error_deadline_ms";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FailureWriterSettings {
    writers: usize,
    queue_capacity: usize,
    deadline: Duration,
}

impl FailureWriterSettings {
    pub(crate) fn from_values(values: &Map<String, Value>) -> Result<Self, &'static str> {
        let read = |key: &'static str, maximum| {
            values
                .get(key)
                .or_else(|| exact_key_default(key))
                .and_then(Value::as_u64)
                .filter(|number| (1..=maximum).contains(number))
                .ok_or(key)
        };
        Ok(Self {
            writers: usize::try_from(read(WRITERS_KEY, 16)?).map_err(|_| WRITERS_KEY)?,
            queue_capacity: usize::try_from(read(QUEUE_CAPACITY_KEY, 4096)?)
                .map_err(|_| QUEUE_CAPACITY_KEY)?,
            deadline: Duration::from_millis(read(DEADLINE_KEY, 5000)?),
        })
    }
}

pub(crate) struct AdmittedFailure {
    pub(super) fence: FenceCapture,
    pub(super) session: Uuid,
    pub(super) project: Uuid,
    pub(super) machine: Uuid,
    pub(super) created_at: OffsetDateTime,
    pub(super) identity: OpenToolErrorIdentity,
}

#[derive(Default)]
pub(crate) struct FailureReceipt {
    armed: OnceLock<Mutex<Option<AdmittedFailure>>>,
}

impl fmt::Debug for FailureReceipt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FailureReceipt").finish_non_exhaustive()
    }
}

impl FailureReceipt {
    pub(crate) fn arm(&self, failure: AdmittedFailure) {
        let _ = self.armed.set(Mutex::new(Some(failure)));
    }

    pub(crate) fn take(&self) -> Option<AdmittedFailure> {
        lock(self.armed.get()?).take()
    }
}

pub(crate) enum FailureKind {
    Evaluation(DriverError),
    Elapsed,
}

/// Shared by the ordinary reply and its outer request cutoff.
#[derive(Debug)]
pub(crate) struct FailureAttempt {
    pub(crate) receipt: FailureReceipt,
    pub(crate) evaluation_error: OnceLock<DriverError>,
    pub(crate) writer: Arc<FailureWriter>,
}

impl FailureAttempt {
    pub(crate) fn new(writer: Arc<FailureWriter>) -> Self {
        Self {
            receipt: FailureReceipt::default(),
            evaluation_error: OnceLock::new(),
            writer,
        }
    }

    pub(crate) fn offer(&self, kind: FailureKind) -> Option<oneshot::Receiver<()>> {
        self.receipt
            .take()
            .and_then(|failure| self.writer.offer(failure, kind))
    }
}

impl FailureKind {
    fn text(&self) -> String {
        match self {
            Self::Evaluation(error) => format!("Workflow evaluation failed: {}", error.text()),
            Self::Elapsed => "policy evaluation unavailable".to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct FailureLossCounts {
    pub(crate) cap: u64,
    pub(crate) expiry: u64,
    pub(crate) shutdown: u64,
    pub(crate) failed: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FailureWriterPoolSize {
    max_size: usize,
}

impl fmt::Display for FailureWriterPoolSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Native pre-dispatch failure writer requires a serve pool of at least two connections (max_size={})",
            self.max_size
        )
    }
}

impl std::error::Error for FailureWriterPoolSize {}

fn writer_permit_count(max_size: usize) -> Result<usize, FailureWriterPoolSize> {
    let count = max_size.saturating_sub(1);
    if count == 0 {
        return Err(FailureWriterPoolSize { max_size });
    }
    Ok(count)
}

#[derive(Clone, Copy)]
enum Loss {
    Cap,
    Expiry,
    Shutdown,
    Failed,
}

struct Job {
    failure: AdmittedFailure,
    kind: FailureKind,
    not_after: Instant,
    done: oneshot::Sender<()>,
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Job>,
    closed: bool,
    counts: FailureLossCounts,
    #[cfg(test)]
    active: usize,
}

impl Queue {
    fn count(&mut self, loss: Loss) {
        let (reason, count) = match loss {
            Loss::Cap => ("cap", &mut self.counts.cap),
            Loss::Expiry => ("expiry", &mut self.counts.expiry),
            Loss::Shutdown => ("shutdown", &mut self.counts.shutdown),
            Loss::Failed => ("failed", &mut self.counts.failed),
        };
        *count = count.saturating_add(1);
        tracing::debug!(target: "gobby.hooks", reason, count = *count, "Native failure record lost");
    }
}

struct Shared {
    pool: Arc<Pool>,
    permits: Semaphore,
    queue: Mutex<Queue>,
    work: Notify,
    #[cfg(test)]
    hooks: Mutex<WriterTestHooks>,
}

pub(crate) struct FailureWriter {
    settings: FailureWriterSettings,
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    workers: tokio::sync::Mutex<JoinSet<()>>,
}

impl fmt::Debug for FailureWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FailureWriter")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl FailureWriter {
    pub(crate) fn new(
        pool: Arc<Pool>,
        settings: FailureWriterSettings,
    ) -> Result<Self, FailureWriterPoolSize> {
        let permits = Semaphore::new(writer_permit_count(pool.status().max_size)?);
        let shared = Arc::new(Shared {
            pool,
            permits,
            queue: Mutex::default(),
            work: Notify::new(),
            #[cfg(test)]
            hooks: Mutex::default(),
        });
        let (stop, stopped) = watch::channel(false);
        let mut workers = JoinSet::new();
        for _ in 0..settings.writers {
            workers.spawn(Arc::clone(&shared).run(stopped.clone()));
        }
        tracing::debug!(target: "gobby.hooks", ?settings, "Native failure writer started");
        Ok(Self {
            settings,
            shared,
            stop,
            workers: tokio::sync::Mutex::new(workers),
        })
    }

    pub(crate) fn offer(
        &self,
        failure: AdmittedFailure,
        kind: FailureKind,
    ) -> Option<oneshot::Receiver<()>> {
        let mut queue = lock(&self.shared.queue);
        if queue.closed {
            queue.count(Loss::Shutdown);
            return None;
        }
        if queue.pending.len() == self.settings.queue_capacity {
            queue.count(Loss::Cap);
            return None;
        }
        let (done, receipt) = oneshot::channel();
        queue.pending.push_back(Job {
            failure,
            kind,
            not_after: self.shared.now() + self.settings.deadline,
            done,
        });
        drop(queue);
        self.shared.work.notify_one();
        Some(receipt)
    }

    pub(crate) fn counts(&self) -> FailureLossCounts {
        lock(&self.shared.queue).counts
    }

    #[cfg(test)]
    fn job_counts(&self) -> (usize, usize) {
        let queue = lock(&self.shared.queue);
        (queue.active, queue.pending.len())
    }

    pub(crate) fn reply_wait_limit(&self) -> Instant {
        Instant::now() + self.settings.deadline
    }

    pub(crate) async fn settle_reply(
        &self,
        receipt: Option<oneshot::Receiver<()>>,
        reply_at: Instant,
        reply: Value,
    ) -> Value {
        if let Some(receipt) = receipt.filter(|_| Instant::now() < reply_at) {
            let _ = timeout_at(reply_at, receipt).await;
        }
        reply
    }

    pub(crate) async fn shutdown(&self, not_after: Instant) -> FailureLossCounts {
        {
            let mut queue = lock(&self.shared.queue);
            queue.closed = true;
            if Instant::now() >= not_after {
                self.cancel_pending(&mut queue);
            }
        }
        self.shared.work.notify_waiters();
        let mut workers = self.workers.lock().await;
        if timeout_at(not_after, async {
            while workers.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            self.cancel_pending(&mut lock(&self.shared.queue));
            while workers.join_next().await.is_some() {}
        }
        self.counts()
    }

    fn cancel_pending(&self, queue: &mut Queue) {
        self.stop.send_replace(true);
        while let Some(job) = queue.pending.pop_front() {
            queue.count(Loss::Shutdown);
            let _ = job.done.send(());
        }
    }

    #[cfg(test)]
    fn install_test_hooks(&self, hooks: WriterTestHooks) {
        *lock(&self.shared.hooks) = hooks;
    }
}

impl Shared {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = lock(&self.hooks).clock.clone() {
            return clock();
        }
        Instant::now()
    }

    async fn next(&self) -> Option<Job> {
        loop {
            let work = self.work.notified();
            tokio::pin!(work);
            work.as_mut().enable();
            {
                let mut queue = lock(&self.queue);
                if let Some(job) = queue.pending.pop_front() {
                    #[cfg(test)]
                    {
                        queue.active += 1;
                    }
                    return Some(job);
                }
                if queue.closed {
                    return None;
                }
            }
            work.await;
        }
    }

    async fn run(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        while let Some(job) = self.next().await {
            let loss = tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => Some(Loss::Shutdown),
                loss = self.persist(&job) => loss,
            };
            #[cfg(test)]
            {
                lock(&self.queue).active -= 1;
            }
            if let Some(loss) = loss {
                lock(&self.queue).count(loss);
            }
            let _ = job.done.send(());
        }
    }

    async fn persist(&self, job: &Job) -> Option<Loss> {
        if self.now() >= job.not_after {
            return Some(Loss::Expiry);
        }
        // Rule evaluation and its audit share this pool. Hold one checkout in
        // reserve by gating writers before they can enter a transaction.
        let Ok(Ok(_permit)) = timeout_at(job.not_after, self.permits.acquire()).await else {
            return Some(Loss::Expiry);
        };
        if self.now() >= job.not_after {
            return Some(Loss::Expiry);
        }
        #[cfg(test)]
        {
            let before_begin = lock(&self.hooks).before_begin.clone();
            if let Some(before_begin) = before_begin
                && (timeout_at(job.not_after, before_begin()).await.is_err()
                    || self.now() >= job.not_after)
            {
                return Some(Loss::Expiry);
            }
        }
        let failure = &job.failure;
        let result = failure
            .fence
            .clone()
            .scope(track_pre_dispatch_failure(
                &self.pool,
                (
                    failure.session,
                    failure.project,
                    failure.machine,
                    failure.created_at,
                ),
                &failure.identity,
                &job.kind.text(),
                job.not_after,
            ))
            .await;
        match result {
            Ok(true) => None,
            Ok(false)
            | Err(SessionVariableError::Transaction(
                TransactionError::Stale(_) | TransactionError::Unfenced,
            )) => Some(Loss::Shutdown),
            Err(SessionVariableError::Transaction(TransactionError::DeadlinePassed)) => {
                Some(Loss::Expiry)
            }
            Err(SessionVariableError::Transaction(TransactionError::Server(error)))
                if error.code().is_some_and(|code| {
                    matches!(
                        *code,
                        tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE
                            | tokio_postgres::error::SqlState::QUERY_CANCELED
                    )
                }) =>
            {
                Some(Loss::Expiry)
            }
            Err(_) if self.now() >= job.not_after => Some(Loss::Expiry),
            Err(_) => {
                tracing::warn!(target: "gobby.hooks", "Native failure record persistence failed");
                Some(Loss::Failed)
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
#[derive(Default)]
struct WriterTestHooks {
    clock: Option<Arc<dyn Fn() -> Instant + Send + Sync>>,
    before_begin:
        Option<Arc<dyn Fn() -> gobby_core::route_family::BoxFut<'static, ()> + Send + Sync>>,
}

#[cfg(test)]
#[path = "pre_dispatch_failure/tests.rs"]
mod tests;
