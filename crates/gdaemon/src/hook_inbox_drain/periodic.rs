//! Worker-backed native inbox maintenance on the recovery drain's spool.

use std::cell::Cell;
use std::future::Future;
use std::io;
use std::sync::{Arc, atomic::AtomicU64};
use std::time::{Duration, SystemTime};

use gobby_core::family::{ConfigEpoch, lifecycle::HookError};
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::write_fence::WriteFence;
use gobby_ingress::inbox::retention::QUARANTINE_PRUNE_MAX_ENTRIES;
use gobby_ingress::maintenance::prune_quarantine;
use rand::Rng;
use time::OffsetDateTime;
use tokio::time::Instant;
use uuid::Uuid;

use super::{Core, HubInboxDrain, ordinary, prepare_drain};

pub(crate) const DRAIN: &str = "hook-inbox-drain";
pub(crate) const PRUNE: &str = "hook-inbox-prune";
pub(crate) const QUARANTINE: &str = "hook-quarantine-retention";
const FRESH_SECONDS: f64 = 120.0;
const MARKER_RETENTION_SECONDS: f64 = 86_400.0;
const PRUNE_LIMIT: usize = 100_000;
const PRUNE_INTERVAL: Duration = Duration::from_secs(3_600);

pub(crate) fn cadence(_epoch: &ConfigEpoch) -> (Duration, Option<Duration>) {
    (
        Duration::from_secs(rand::thread_rng().gen_range(55..=65)),
        None,
    )
}

#[derive(Default)]
pub(super) struct PeriodicState {
    attempted: bool,
    may_prune: bool,
    next_prune: Option<Instant>,
}

impl PeriodicState {
    fn start_drain(&mut self) {
        self.may_prune = std::mem::replace(&mut self.attempted, true);
    }

    fn take_due_prune(&mut self, now: Instant) -> bool {
        if std::mem::take(&mut self.may_prune) && self.next_prune.is_none_or(|due| now >= due) {
            self.next_prune = Some(now + PRUNE_INTERVAL);
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy)]
enum Step {
    Drain,
    Prune,
    Quarantine,
}

pub(crate) fn drain(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::Drain)
}

pub(crate) fn prune(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::Prune)
}

pub(crate) fn quarantine(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    build(context, Step::Quarantine)
}

fn build(context: &NativeContext<'_>, step: Step) -> io::Result<Arc<dyn NativeStep>> {
    crate::hook_spool::require_drain_provider()?;
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("hook inbox requires a lease fence"))?;
    let family = context
        .family
        .ok_or_else(|| io::Error::other("hook inbox requires a family context"))?;
    let drain = family
        .extension::<HubInboxDrain>()
        .ok_or_else(|| io::Error::other("native hook inbox is not registered"))?;
    let pool = family
        .serve_pool()
        .filter(|pool| Arc::ptr_eq(pool, &drain.core.pool))
        .ok_or_else(|| io::Error::other("hook inbox requires the shared serve pool"))?;
    let capture = pool
        .capture_fence_for(fence)
        .ok_or_else(|| io::Error::other("hook inbox pool does not match the lease fence"))?;
    Ok(Arc::new(BoundInbox {
        drain,
        step,
        capture,
        fence: fence.clone(),
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

struct BoundInbox {
    drain: Arc<HubInboxDrain>,
    step: Step,
    capture: FenceCapture,
    fence: WriteFence,
    clock: fn() -> SystemTime,
}

impl NativeStep for BoundInbox {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
        let drain = self.drain.clone();
        let step = self.step;
        let capture = self.capture.clone();
        let attempt = PeriodicAttempt {
            fence: self.fence.clone(),
            anchor: context.map_or_else(self.clock, |context| context.utc_anchor),
            stop,
        };
        Box::pin(async move {
            let result = capture.scope(drain.core.run_periodic(step, attempt)).await;
            NativeOutcome {
                ok: result.is_ok(),
                error: result.err().map(|error| format!("{error:?}")),
                next_delay: None,
                count: None,
            }
        })
    }
}

#[derive(Clone)]
pub(super) struct PeriodicAttempt {
    fence: WriteFence,
    anchor: SystemTime,
    stop: NativeStop,
}

impl PeriodicAttempt {
    pub(super) fn check_live(&self, pool: &Pool) -> Result<(), HookError> {
        if *self.stop.0.borrow() || self.stop.0.has_changed().is_err() {
            return Err(ordinary("the periodic inbox attempt is stopping"));
        }
        if pool.capture_fence_for(&self.fence).is_none() {
            return Err(ordinary("the periodic inbox attempt lost its lease fence"));
        }
        Ok(())
    }

    pub(super) async fn preflight(&self, pool: &Pool) -> Result<(), HookError> {
        self.check_live(pool)?;
        pool.transaction::<_, TransactionError, _>(None, async |tx| {
            tx.query_one("SELECT 1", &[]).await?;
            Ok(())
        })
        .await
        .map_err(ordinary)?;
        self.check_live(pool)
    }

    pub(super) fn is_fresh(&self, path: &std::path::Path) -> bool {
        super::Ledger::is_fresh(path, Some(self.anchor.into()), FRESH_SECONDS)
    }
}

impl Core {
    async fn run_periodic(
        self: &Arc<Self>,
        step: Step,
        attempt: PeriodicAttempt,
    ) -> Result<(), HookError> {
        attempt.check_live(&self.pool)?;
        let mut stop = attempt.stop.clone();
        let guard = tokio::select! {
            biased;
            _ = stop.stopped() => return Err(ordinary("the periodic inbox attempt is stopping")),
            guard = self.pass.clone().lock_owned() => guard,
        };
        let core = self.clone();
        let done = self.spawn_work(guard, async move {
            attempt.check_live(&core.pool)?;
            match step {
                Step::Drain => {
                    super::barrier::locked(&core.periodic).start_drain();
                    trace_pass(
                        "periodic",
                        core.pass(super::DrainWindow::Periodic(&attempt), &AtomicU64::new(0)),
                    )
                    .await
                }
                Step::Prune => core.prune_periodic(attempt).await,
                Step::Quarantine => core.prune_quarantine_periodic(attempt).await,
            }
        })?;
        done.await.map_err(super::barrier::ended)?
    }

    async fn prune_periodic(self: &Arc<Self>, attempt: PeriodicAttempt) -> Result<(), HookError> {
        if !super::barrier::locked(&self.periodic).take_due_prune(Instant::now()) {
            return Ok(());
        }
        attempt.preflight(&self.pool).await?;
        let inbox = self.inbox.clone();
        let core = Arc::clone(self);
        let check = attempt.clone();
        let lock = tokio::task::spawn_blocking(move || {
            core.check_periodic(Some(&check)).map_err(ordinary)?;
            prepare_drain(&inbox).map_err(ordinary)
        })
        .await
        .map_err(ordinary)??;
        let Some(lock) = lock else {
            return Ok(());
        };
        attempt.preflight(&self.pool).await?;
        self.check_periodic(Some(&attempt)).map_err(ordinary)?;
        self.ledger
            .prune(
                Some(OffsetDateTime::from(attempt.anchor)),
                MARKER_RETENTION_SECONDS,
                PRUNE_LIMIT,
            )
            .await
            .map_err(ordinary)?;
        attempt.preflight(&self.pool).await?;
        let inbox = self.inbox.clone();
        let core = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            core.check_periodic(Some(&attempt)).map_err(ordinary)?;
            gobby_ingress::maintenance::prune_inbox_temps(&inbox, attempt.anchor, PRUNE_LIMIT);
            Ok(())
        })
        .await
        .map_err(ordinary)?
    }

    async fn prune_quarantine_periodic(
        self: &Arc<Self>,
        attempt: PeriodicAttempt,
    ) -> Result<(), HookError> {
        attempt.preflight(&self.pool).await?;
        let quarantine = self.inbox.join("quarantine");
        let core = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            core.check_periodic(Some(&attempt)).map_err(ordinary)?;
            let result =
                prune_quarantine(&quarantine, attempt.anchor, QUARANTINE_PRUNE_MAX_ENTRIES);
            if result.deleted > 0 {
                tracing::info!(
                    target: "gobby.hooks",
                    event = "hook_quarantine_pruned",
                    examined = result.examined,
                    deleted = result.deleted,
                    backlog_remaining = result.truncated,
                    "Pruned expired hook quarantine files"
                );
            }
            Ok(())
        })
        .await
        .map_err(ordinary)?
    }
}

tokio::task_local! {
    static TRACE: PassTrace;
}

struct PassTrace {
    id: Uuid,
    phase: &'static str,
    wins: Cell<u64>,
}

pub(crate) async fn trace_pass<T>(phase: &'static str, work: impl Future<Output = T>) -> T {
    TRACE
        .scope(
            PassTrace {
                id: Uuid::new_v4(),
                phase,
                wins: Cell::new(0),
            },
            work,
        )
        .await
}

pub(crate) fn record_dispatch_settled(envelope_id: &str) {
    let _ = TRACE.try_with(|trace| {
        trace.wins.set(trace.wins.get() + 1);
        tracing::info!(target: "gobby.hooks", envelope_id = %envelope_id, phase = %trace.phase,
            pass_id = %trace.id, "hook_inbox_dispatch_settled");
    });
}

pub(super) fn record_completed_periodic_pass() {
    let _ = TRACE.try_with(|trace| {
        tracing::info!(target: "gobby.hooks", phase = %trace.phase, pass_id = %trace.id,
            wins = trace.wins.get(), "hook_inbox_periodic_pass_completed");
    });
}
