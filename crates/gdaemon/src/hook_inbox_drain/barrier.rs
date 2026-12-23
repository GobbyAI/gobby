//! The drain's owned passes and the startup barrier over them (Python
//! `drain_hook_inbox_barrier`, `start_replay` and `stop_hook_inbox_replays`,
//! `src/gobby/hooks/inbox.py:845-966`, `inbox_lifecycle.py:17-39`).
//!
//! Every pass runs in a task the drain owns and holds the pass lock until it ends, so a barrier
//! that stops waiting leaves its pass running and queues nothing behind it. A hook settled by
//! any pass renews every waiting barrier's budget from the instant it settled; a budget that
//! has run out stays out. No renewal passes the hard limit from the barrier's start, which
//! Python lacks (record.md T-17). A pass that fails, as on a ledger or inbox file error
//! Python lets propagate, fails the barrier too (T-4). `stop` refuses new passes and ends the
//! owned ones.

use super::{
    Core, DrainWindow, HubInboxDrain, SESSION_HEADER, header, nonempty, ordinary,
    periodic::trace_pass,
};
use crate::hook_spool::require_drain_provider;
use gobby_core::{
    family::lifecycle::HookError, postgres_pool::FenceCapture, recovery_step::DrainFields,
};
use serde_json::{Map, Value};
use std::{
    collections::BTreeSet,
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{OwnedMutexGuard, oneshot},
    task::JoinHandle,
    time::Instant,
};

const RUN_HEADER: &str = "X-Gobby-Agent-Run-Id";

/// The drain's pass tasks, and whether it has begun to stop.
#[derive(Default)]
pub(super) struct Passes {
    stopping: bool,
    tasks: Vec<JoinHandle<()>>,
}

/// A barrier's budget. `None` once it has run out, so no later settlement revives it. Every
/// deadline stays at or before `cap`, the hard limit from the barrier's start.
pub(super) struct Budget {
    length: Duration,
    cap: Option<Instant>,
    deadline: Mutex<Option<Instant>>,
}

impl Budget {
    fn new(length: Duration, hard: Duration, now: Instant) -> Self {
        let cap = now.checked_add(hard);
        Self {
            length,
            cap,
            deadline: Mutex::new(Self::bounded(now, length, cap)),
        }
    }

    /// One budget from `now`, no later than `cap`. An end no `Instant` holds is left to the
    /// other bound; with neither, the budget is spent.
    fn bounded(now: Instant, length: Duration, cap: Option<Instant>) -> Option<Instant> {
        match (now.checked_add(length), cap) {
            (Some(end), Some(cap)) => Some(end.min(cap)),
            (end, cap) => end.or(cap),
        }
    }

    /// A hook settled at `now` restarts the budget from `now`, unless it had already run out.
    pub(super) fn renew(&self, now: Instant) {
        let mut deadline = locked(&self.deadline);
        if deadline.is_some_and(|deadline| now < deadline) {
            *deadline = Self::bounded(now, self.length, self.cap);
        }
    }

    /// Answers whether the budget has run out by `now`, and keeps it out if so.
    fn expire_if_due(&self, now: Instant) -> bool {
        let mut deadline = locked(&self.deadline);
        if deadline.is_some_and(|deadline| now < deadline) {
            return false;
        }
        *deadline = None;
        true
    }

    fn deadline(&self) -> Option<Instant> {
        *locked(&self.deadline)
    }
}

/// A budget the drain renews while its barrier waits.
struct Registered<'a> {
    core: &'a Core,
    budget: Arc<Budget>,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        locked(&self.core.budgets).retain(|budget| !Arc::ptr_eq(budget, &self.budget));
    }
}

impl Core {
    pub(super) fn stopping(&self) -> bool {
        locked(&self.passes).stopping
    }

    /// Renews every waiting barrier's budget for a hook settled at `now`.
    pub(super) fn settled(&self, now: Instant) {
        for budget in locked(&self.budgets).iter() {
            budget.renew(now);
        }
    }

    fn register(&self, length: Duration, hard: Duration) -> Registered<'_> {
        let budget = Arc::new(Budget::new(length, hard, Instant::now()));
        locked(&self.budgets).push(budget.clone());
        Registered { core: self, budget }
    }

    /// Starts a pass that owns `guard` until it ends. A stopping drain starts none: the check
    /// and the registration share `stop`'s lock.
    fn spawn_pass(
        self: &Arc<Self>,
        guard: OwnedMutexGuard<()>,
        horizon_ms: i64,
        own: Arc<AtomicU64>,
    ) -> Result<oneshot::Receiver<Result<(), HookError>>, HookError> {
        let core = self.clone();
        self.spawn_work(guard, async move {
            trace_pass(
                "recovery",
                core.pass(DrainWindow::Recovery(horizon_ms), &own),
            )
            .await
        })
    }

    pub(super) fn spawn_work(
        &self,
        guard: OwnedMutexGuard<()>,
        work: impl Future<Output = Result<(), HookError>> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<(), HookError>>, HookError> {
        let mut passes = locked(&self.passes);
        if passes.stopping {
            return Err(ordinary("the drain is stopping"));
        }
        passes.tasks.retain(|task| !task.is_finished());
        let (sender, receiver) = oneshot::channel();
        passes
            .tasks
            .push(tokio::spawn(FenceCapture::carry(async move {
                let _guard = guard;
                let _ = sender.send(work.await);
            })));
        Ok(receiver)
    }
}

impl HubInboxDrain {
    /// One pass. Envelopes whose filename timestamp is at or after `restart_horizon_ms`
    /// are live and left to the periodic drain. While another owner holds the inbox's
    /// drain lock the pass changes nothing and only reports what remains. The pass is the
    /// drain's own: dropping this call does not end it, and a stopping drain refuses it.
    pub async fn drain_once(&self, restart_horizon_ms: i64) -> Result<DrainFields, HookError> {
        require_drain_provider().map_err(ordinary)?;
        let guard = self.core.pass.clone().lock_owned().await;
        let own = Arc::new(AtomicU64::new(0));
        let done = self
            .core
            .spawn_pass(guard, restart_horizon_ms, own.clone())?;
        done.await.map_err(ended)??;
        self.core
            .classify(own.load(Ordering::Relaxed), restart_horizon_ms, false)
            .await
    }

    /// Python `drain_hook_inbox_barrier`: passes until no residue remains or the budget runs
    /// out. Each hook any pass settles renews the budget from its settle instant. On timeout
    /// the pass in flight keeps running and the answer names the residue's sessions and runs;
    /// `replayed` counts only this barrier's own passes.
    pub async fn barrier(
        &self,
        restart_horizon_ms: i64,
        budget: Duration,
        hard: Duration,
        poll: Duration,
    ) -> Result<DrainFields, HookError> {
        require_drain_provider().map_err(ordinary)?;
        let core = &self.core;
        let registered = core.register(budget, hard);
        let budget = &*registered.budget;
        let own = Arc::new(AtomicU64::new(0));
        // Everything up to the timeout snapshot runs inside the budget, as in Python: a lock,
        // an answer or a listing that arrives once it has run out is a timeout.
        loop {
            let Some(guard) = within(budget, core.pass.clone().lock_owned()).await else {
                break;
            };
            let done = core.spawn_pass(guard, restart_horizon_ms, own.clone())?;
            let Some(answer) = within(budget, done).await else {
                break;
            };
            answer.map_err(ended)??;
            let classified = core.classify(own.load(Ordering::Relaxed), restart_horizon_ms, false);
            let Some(fields) = within(budget, classified).await else {
                break;
            };
            let fields = fields?;
            if fields.residue_hook_count == 0 {
                return Ok(fields);
            }
            if within(budget, tokio::time::sleep(poll)).await.is_none() {
                break;
            }
        }
        core.classify(own.load(Ordering::Relaxed), restart_horizon_ms, true)
            .await
    }

    /// Python `stop_hook_inbox_replays`: refuses every later pass, a barrier already waiting
    /// for the pass lock included, aborts the owned passes, and waits up to `timeout` for the
    /// pass lock. Every pass task owns that lock until its future is gone, so taking it
    /// proves they all ended, whether this call is dropped or runs beside another. `Ok`
    /// means every pass task ended; a blocking file step or a dispatcher lease a pass started
    /// may still be finishing. A pass that has not ended is reported, never claimed.
    pub async fn stop(&self, timeout: Duration) -> Result<(), HookError> {
        let tasks = {
            let mut passes = locked(&self.core.passes);
            passes.stopping = true;
            std::mem::take(&mut passes.tasks)
        };
        for task in &tasks {
            task.abort();
        }
        let quiesce = async {
            for task in tasks {
                let _ = task.await;
            }
            let _pass = self.core.pass.lock().await;
        };
        match tokio::time::timeout(timeout, quiesce).await {
            Ok(()) => Ok(()),
            Err(_) => Err(ordinary(format!(
                "a hub inbox pass did not end within {timeout:?}"
            ))),
        }
    }
}

/// Runs `work` until it finishes or `budget` runs out; renewals move the wait's end. Work that
/// finishes only once the budget has run out is a timeout, and its output is dropped.
async fn within<T>(budget: &Budget, work: impl Future<Output = T>) -> Option<T> {
    let mut work = std::pin::pin!(work);
    loop {
        let deadline = budget.deadline()?;
        tokio::select! {
            biased;
            done = &mut work => {
                return (!budget.expire_if_due(Instant::now())).then_some(done);
            }
            () = tokio::time::sleep_until(deadline) => {
                if budget.expire_if_due(Instant::now()) {
                    return None;
                }
            }
        }
    }
}

/// A valid residue hook's sessions and runs: the session and run headers in any ASCII case,
/// as the drain's own session selector reads them, and the terminal context's ids.
pub(super) fn identities(
    envelope: &Map<String, Value>,
    runs: &mut BTreeSet<String>,
    sessions: &mut BTreeSet<String>,
) {
    let context = envelope
        .get("input_data")
        .and_then(|data| data.get("terminal_context"));
    let id = |key| nonempty(context.and_then(|context| context.get(key)));
    sessions.extend(
        header(envelope, SESSION_HEADER)
            .into_iter()
            .chain(id("gobby_session_id"))
            .map(str::to_owned),
    );
    runs.extend(
        header(envelope, RUN_HEADER)
            .into_iter()
            .chain(id("gobby_agent_run_id"))
            .map(str::to_owned),
    );
}

pub(super) fn ended(_: oneshot::error::RecvError) -> HookError {
    ordinary("the pass ended without an answer")
}

pub(super) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Work already finished when the wait begins, against a budget whose deadline has
    /// passed: the deadline decides, so the output is dropped and the budget stays out.
    #[tokio::test]
    async fn work_ready_only_after_the_deadline_is_a_timeout() {
        let budget = Budget::new(Duration::ZERO, Duration::ZERO, Instant::now());
        assert_eq!(within(&budget, std::future::ready(7)).await, None);
        assert_eq!(budget.deadline(), None);
    }

    #[tokio::test]
    async fn work_ready_inside_the_budget_is_kept() {
        let budget = Budget::new(
            Duration::from_secs(3_600),
            Duration::from_secs(3_600),
            Instant::now(),
        );
        assert_eq!(within(&budget, std::future::ready(7)).await, Some(7));
    }

    /// A settlement before the deadline renews from its own instant; one at the deadline, or
    /// any after the budget ran out, changes nothing.
    #[test]
    fn a_spent_budget_is_never_renewed() {
        let start = Instant::now();
        let budget = Budget::new(Duration::from_secs(10), Duration::from_secs(3_600), start);
        budget.renew(start + Duration::from_secs(4));
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(14)));
        budget.renew(start + Duration::from_secs(14));
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(14)));
        assert!(!budget.expire_if_due(start + Duration::from_secs(13)));
        assert!(budget.expire_if_due(start + Duration::from_secs(14)));
        budget.renew(start + Duration::from_secs(5));
        assert_eq!(budget.deadline(), None);
        assert!(budget.expire_if_due(start));
    }

    /// The hard limit bounds the budget from the barrier's start: renewals slide the deadline
    /// only up to it, and it is spent there however recently a hook settled.
    #[test]
    fn renewals_never_pass_the_hard_limit() {
        let start = Instant::now();
        let budget = Budget::new(Duration::from_secs(10), Duration::from_secs(25), start);
        budget.renew(start + Duration::from_secs(8));
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(18)));
        budget.renew(start + Duration::from_secs(17));
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(25)));
        budget.renew(start + Duration::from_secs(24));
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(25)));
        assert!(!budget.expire_if_due(start + Duration::from_secs(24)));
        assert!(budget.expire_if_due(start + Duration::from_secs(25)));
        assert_eq!(budget.deadline(), None);
    }

    /// A hard limit shorter than one budget bounds the very first deadline.
    #[test]
    fn a_hard_limit_inside_the_budget_bounds_the_first_deadline() {
        let start = Instant::now();
        let budget = Budget::new(Duration::from_secs(10), Duration::from_secs(4), start);
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(4)));
    }

    /// A budget past what an `Instant` can hold never overflows: the hard limit caps it.
    #[test]
    fn an_unbounded_budget_is_capped_without_overflow() {
        let start = Instant::now();
        let budget = Budget::new(Duration::MAX, Duration::from_secs(25), start);
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(25)));
        budget.renew(start + Duration::from_secs(1));
        assert_eq!(budget.deadline(), Some(start + Duration::from_secs(25)));
    }
}
