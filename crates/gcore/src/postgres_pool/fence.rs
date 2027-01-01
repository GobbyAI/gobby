//! A pool's write-fence binding: what its guarded transactions run under.
//!
//! A pool is dormant until it is armed, and a dormant pool's transactions send no extra
//! statement. An armed pool's transactions run the write fence's prelude with the bound epoch.
//! A pool is armed before its first transaction ([`Pool::with_fence`]) and is never disarmed:
//! [`Pool::revoke_fence`] leaves it refusing every guarded transaction without sending one.
//!
//! A pool that outlives one lease lifetime (the serve pool) is rebound at each lifetime's
//! admission. Work admitted under an earlier binding keeps it: a request captures its pool's
//! binding once at admission ([`Pool::capture_fence`]) and runs inside
//! [`FenceCapture::scope`], so a transaction it opens after a rebind is still bound to the
//! epoch it was admitted under, and refuses.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use super::{Pool, TransactionError};
use crate::write_fence::{StaleAuthority, WriteFence, prelude};

/// What one transaction is bound to.
#[derive(Clone, Debug, Default)]
pub(super) enum Binding {
    /// Never armed: no prelude, no extra statement.
    #[default]
    Dormant,
    /// The prelude runs with this fence.
    Armed(Arc<WriteFence>),
    /// Armed once and revoked: every guarded transaction refuses before its checkout.
    Revoked,
}

/// The binding one pool hands to its next transactions.
#[derive(Debug, Default)]
pub(super) struct FenceSlot {
    binding: RwLock<Binding>,
    changed: Notify,
}

impl FenceSlot {
    fn current(&self) -> Binding {
        self.binding
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, binding: Binding) {
        *self.binding.write().unwrap_or_else(PoisonError::into_inner) = binding;
        self.changed.notify_waiters();
    }
}

tokio::task_local! {
    static CAPTURED: FenceCapture;
    /// The end of the turn this task is inside, if a limit is in force.
    static TURN: Option<Instant>;
}

/// One pool's binding as a request saw it at admission.
#[derive(Clone, Debug)]
pub struct FenceCapture {
    slot: Arc<FenceSlot>,
    binding: Binding,
    /// Set once a transaction this capture bound is refused for stale or revoked authority;
    /// shared by clones and never reset.
    refused: Arc<AtomicBool>,
    /// How long the transactions this capture binds may take.
    limit: Option<Limit>,
}

impl FenceCapture {
    /// Returns the fence for this capture while it is the pool's current armed binding.
    ///
    /// The returned fence is for database checks. It does not admit effects after this
    /// binding is revoked. Use `with_current_binding` for subsequent local admission.
    pub fn write_fence_for(&self, pool: &Pool) -> Result<WriteFence, TransactionError> {
        self.with_current_binding(pool, || match &self.binding {
            Binding::Armed(fence) => Ok(fence.as_ref().clone()),
            _ => Err(TransactionError::Unfenced),
        })?
    }

    /// Pin this pool's captured binding through one synchronous external effect.
    /// The caller must already hold the deployment fence. Keep the effect short and
    /// independent of the pool, since revocation and rebinding wait for it to finish.
    pub fn with_current_binding<T>(
        &self,
        pool: &Pool,
        effect: impl FnOnce() -> T,
    ) -> Result<T, TransactionError> {
        if !Arc::ptr_eq(&self.slot, &pool.fence) || matches!(self.binding, Binding::Dormant) {
            return Err(TransactionError::Unfenced);
        }
        let current = self
            .slot
            .binding
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if !matches!((&*current, &self.binding),
            (Binding::Armed(active), Binding::Armed(bound))
                if Arc::ptr_eq(active, bound) && !bound.is_lost())
        {
            self.refused.store(true, Ordering::Release);
            return Err(StaleAuthority::revoked().into());
        }
        Ok(effect())
    }

    /// Long-lived workers must stop admitting writes after local revocation or a lost lease,
    /// even when the database epoch has not advanced yet.
    pub fn is_current(&self) -> bool {
        match (&self.binding, self.slot.current()) {
            (Binding::Dormant, Binding::Dormant) => true,
            (Binding::Armed(original), Binding::Armed(current)) => {
                Arc::ptr_eq(original, &current) && !original.is_lost()
            }
            _ => false,
        }
    }

    /// Wait until the pool is revoked or rebound, for a worker that may sit idle. A lease lost
    /// without either is seen only by [`Self::is_current`].
    pub async fn replaced(&self) {
        loop {
            // Created before the check, so a change in between still wakes it.
            let changed = self.slot.changed.notified();
            if !self.is_current() {
                return;
            }
            changed.await;
        }
    }

    /// Whether the lease this capture is bound to was lost. A dormant or revoked binding, or a
    /// rebind since, answers false.
    pub fn authority_lost(&self) -> bool {
        matches!(&self.binding, Binding::Armed(fence) if fence.is_lost())
    }

    pub fn is_armed_for(&self, pool: &Pool) -> bool {
        Arc::ptr_eq(&self.slot, &pool.fence) && matches!(self.binding, Binding::Armed(_))
    }

    /// The epoch observed at admission, including on a superseded capture.
    pub fn captured_epoch(&self) -> Option<i64> {
        match &self.binding {
            Binding::Armed(fence) => Some(fence.epoch()),
            Binding::Dormant | Binding::Revoked => None,
        }
    }

    /// Whether the pool still hands out the fence this capture holds: armed, its lease not lost,
    /// and neither revoked nor rebound to another lease since.
    pub fn is_current_for(&self, pool: &Pool) -> bool {
        Arc::ptr_eq(&self.slot, &pool.fence)
            && matches!(
                (&self.binding, pool.fence.current()),
                (Binding::Armed(captured), Binding::Armed(live))
                    if *captured == live && !captured.is_lost() && !live.is_lost()
            )
    }

    /// Whether both captures took the same armed binding of the same pool. A lease that was lost
    /// and won again in between is another binding, whatever its epoch.
    pub fn same_lease(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.slot, &other.slot)
            && matches!(
                (&self.binding, &other.binding),
                (Binding::Armed(mine), Binding::Armed(theirs)) if Arc::ptr_eq(mine, theirs)
            )
    }

    /// Runs `work` with this capture in force: the captured pool's transactions inside it use
    /// the captured binding, not the pool's current one.
    pub fn scope<F: Future>(self, work: F) -> impl Future<Output = F::Output> {
        // Boxed here and in the wrappers below: a hook's future is large, and each wrapper
        // that holds it inline puts one more copy on the stack.
        CAPTURED.scope(self, Box::pin(work))
    }

    /// The capture in force on this task, for work it hands to a spawned task.
    pub fn current() -> Option<Self> {
        CAPTURED.try_with(Clone::clone).ok()
    }

    /// Returns the current task's capture only if it belongs to this exact pool.
    /// The captured binding and refusal flag are preserved regardless of liveness.
    pub fn current_for(pool: &Pool) -> Option<Self> {
        CAPTURED
            .try_with(|capture| Arc::ptr_eq(&capture.slot, &pool.fence).then(|| capture.clone()))
            .ok()
            .flatten()
    }

    /// Whether both captures carry the same armed lease on the same pool.
    pub fn same_authority(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.slot, &other.slot)
            && matches!(
                (&self.binding, &other.binding),
                (Binding::Armed(left), Binding::Armed(right)) if left == right
            )
    }

    /// Whether a transaction bound by this capture, or by a clone of it, was refused because its
    /// authority was revoked or its epoch had risen.
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Acquire)
    }

    /// Record a stale binding refused before entering a transaction.
    pub fn note_refused(&self) {
        self.refused.store(true, Ordering::Release);
    }

    /// The same capture with a flag of its own, for one unit of work inside a wider capture.
    #[must_use]
    pub fn with_own_flag(&self) -> Self {
        Self {
            slot: Arc::clone(&self.slot),
            binding: self.binding.clone(),
            refused: Arc::default(),
            limit: self.limit.clone(),
        }
    }

    /// The same capture, whose pool's transactions each end `limit` after their own start. A
    /// transaction with an explicit deadline keeps that one, and a tighter timeout set inside a
    /// transaction stays in force. Work carried to a spawned task keeps the limit.
    #[must_use]
    pub fn with_transaction_limit(self, limit: Duration) -> Self {
        self.limited(Limit::Each(limit))
    }

    /// The same capture, whose pool's transactions share `limit`: each uses up the time it
    /// takes, its connection wait included. Once that is gone, every later one still gets
    /// `minimum`; without one it is refused before it asks for a connection. An explicit deadline
    /// counts when it is the earlier one. Work carried to a spawned task draws on the same time,
    /// unless [`Self::carry_apart`] starts it.
    #[must_use]
    pub fn with_shared_limit(self, limit: Duration, minimum: Duration) -> Self {
        self.limited(Limit::Shared(Arc::new(Budget {
            limit,
            minimum,
            used: Mutex::default(),
        })))
    }

    /// The same capture, whose pool's transactions all end at `cutoff`, as does every read run
    /// through [`Self::cut`]. An explicit deadline counts when it is the earlier one. Work
    /// carried to a spawned task outlives the cutoff: its transactions end `carried` after their
    /// own start.
    #[must_use]
    pub fn with_cutoff(self, cutoff: Instant, carried: Duration) -> Self {
        self.limited(Limit::Until { cutoff, carried })
    }

    fn limited(self, limit: Limit) -> Self {
        Self {
            limit: Some(limit),
            ..self
        }
    }

    /// Whether the transactions under [`Self::with_shared_limit`] have used up their time.
    pub fn shared_limit_used_up(&self) -> bool {
        matches!(&self.limit, Some(Limit::Shared(budget)) if budget.left().is_zero())
    }

    /// The cutoff in force on this task, if [`Self::with_cutoff`] set one.
    pub fn cutoff() -> Option<Instant> {
        CAPTURED
            .try_with(|capture| match capture.limit {
                Some(Limit::Until { cutoff, .. }) => Some(cutoff),
                _ => None,
            })
            .ok()
            .flatten()
    }

    /// `read`, ended at the cutoff in force on this task, if any. Past it, `read` never starts.
    /// This is for reads outside a transaction, which end at no limit of their own.
    pub fn cut<F: Future>(read: F) -> impl Future<Output = Result<F::Output, TransactionError>> {
        let read = Box::pin(read);
        async move {
            match Self::cutoff() {
                None => Ok(read.await),
                Some(cutoff) if Instant::now() >= cutoff => Err(TransactionError::DeadlinePassed),
                Some(cutoff) => tokio::time::timeout_at(cutoff, read)
                    .await
                    .map_err(|_| TransactionError::DeadlinePassed),
            }
        }
    }

    /// Whether the capture in force on this task, if any, saw such a refusal.
    pub fn current_refused() -> bool {
        Self::current().is_some_and(|capture| capture.refused())
    }

    /// `work` carrying the capture in force on this task, if any, for `tokio::spawn`: a task
    /// spawned from a request keeps the binding the request entered with.
    pub fn carry<F: Future>(work: F) -> impl Future<Output = F::Output> {
        Self::carried(work, |capture| match capture.limit {
            Some(Limit::Until { .. }) => capture.apart(),
            _ => capture,
        })
    }

    /// [`Self::carry`] for work that does not draw on the request's shared limit.
    pub fn carry_apart<F: Future>(work: F) -> impl Future<Output = F::Output> {
        Self::carried(work, Self::apart)
    }

    /// The same capture for work that outlives the request: each of its transactions may take the
    /// whole limit, whatever the request has used of it.
    #[must_use]
    pub fn apart(mut self) -> Self {
        self.limit = self.limit.map(|limit| match limit {
            Limit::Until { carried, .. } => Limit::Each(carried),
            Limit::Shared(budget) => Limit::Each(budget.limit),
            limit @ Limit::Each(_) => limit,
        });
        self
    }

    fn carried<F: Future>(work: F, change: fn(Self) -> Self) -> impl Future<Output = F::Output> {
        let capture = Self::current().map(change);
        async move {
            match capture {
                Some(capture) => capture.scope(work).await,
                None => work.await,
            }
        }
    }
}

/// How long a capture's transactions may take.
#[derive(Clone, Debug)]
enum Limit {
    /// Each one this long, from its own start.
    Each(Duration),
    /// All of them together.
    Shared(Arc<Budget>),
    /// All of them until `cutoff`; carried work gets `carried` for each.
    Until { cutoff: Instant, carried: Duration },
}

/// The time the transactions of one request share.
#[derive(Debug)]
struct Budget {
    limit: Duration,
    /// What each transaction still gets once `limit` is used up.
    minimum: Duration,
    used: Mutex<Duration>,
}

impl Budget {
    fn used(&self) -> MutexGuard<'_, Duration> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn left(&self) -> Duration {
        self.limit.saturating_sub(*self.used())
    }
}

/// One turn under the limit in force: a transaction, or a wait together with its transaction.
/// Dropping it uses up the time it took.
#[derive(Debug)]
#[must_use = "the turn ends when it is dropped"]
pub struct LimitedTurn {
    deadline: Option<Instant>,
    charge: Option<(Arc<Budget>, Instant)>,
}

impl LimitedTurn {
    /// When the turn has to end, if a limit is in force.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Runs `work` as part of this turn: a transaction inside it ends with the turn and is not
    /// counted again.
    pub fn scope<F: Future>(&self, work: F) -> impl Future<Output = F::Output> {
        TURN.scope(self.deadline, Box::pin(work))
    }
}

impl Drop for LimitedTurn {
    fn drop(&mut self) {
        if let Some((budget, started)) = &self.charge {
            let took = started.elapsed();
            let mut used = budget.used();
            *used = used.saturating_add(took);
        }
    }
}

/// Runs a transaction's body as part of the turn that ends at `limit`.
pub(super) fn in_turn<F: Future>(
    limit: Option<Instant>,
    body: F,
) -> impl Future<Output = F::Output> {
    TURN.scope(limit, Box::pin(body))
}

impl Pool {
    /// Recheck admission after a row wait, on a READ COMMITTED transaction already held
    /// on this pool. For external I/O only: this read takes no deployment lock, so authority
    /// can change immediately afterward. Database writes still require a guarded transaction.
    pub async fn check_external_authority(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
    ) -> Result<(), TransactionError> {
        let bound = match self.binding() {
            Binding::Armed(bound) => bound,
            Binding::Dormant => return Err(TransactionError::Unfenced),
            Binding::Revoked => {
                self.note_refused();
                return Err(StaleAuthority::revoked().into());
            }
        };
        let row = tx.query_opt(&prelude().epoch, &[&bound.token()]).await?;
        let epoch = row.map(|row| row.try_get(0)).transpose()?;
        let result = bound.check(epoch).and_then(|()| {
            if matches!(self.fence.current(), Binding::Armed(current) if current == bound) {
                Ok(())
            } else {
                Err(StaleAuthority::revoked())
            }
        });
        if result.is_err() {
            self.note_refused();
        }
        result.map_err(Into::into)
    }

    /// Arms a pool before its first use with the lease lifetime's fence. It is never dormant
    /// again.
    #[must_use]
    pub fn with_fence(self, fence: WriteFence) -> Self {
        self.fence.set(Binding::Armed(Arc::new(fence)));
        self
    }

    /// Binds the pool's later transactions to a new lease lifetime's fence. Work already
    /// admitted keeps the binding it captured.
    pub fn rebind_fence(&self, fence: WriteFence) {
        self.fence.set(Binding::Armed(Arc::new(fence)));
    }

    /// Refuses every later guarded transaction before its checkout until the next
    /// [`Self::rebind_fence`]. A pool revoked once is never dormant again.
    pub fn revoke_fence(&self) {
        self.fence.set(Binding::Revoked);
    }

    /// Whether the lease behind the binding a transaction opened now would use was lost. For an
    /// effect no transaction guards; a dormant or revoked pool answers false.
    pub fn authority_lost(&self) -> bool {
        self.effective_capture().authority_lost()
    }

    /// The capture of this pool in force on this task, else a new one of its current binding:
    /// what a transaction opened now runs under, for an effect that another task dispatches.
    pub fn effective_capture(&self) -> FenceCapture {
        FenceCapture::current_for(self).unwrap_or_else(|| self.capture_fence())
    }

    /// This pool's current binding, for one request to keep through its handling.
    pub fn capture_fence(&self) -> FenceCapture {
        FenceCapture {
            slot: Arc::clone(&self.fence),
            binding: self.fence.current(),
            refused: Arc::default(),
            limit: None,
        }
    }

    /// A turn that starts now under the limit of this pool's capture in force, if it has one. A
    /// limit with no time left refuses it.
    pub fn limited_turn(&self) -> Result<LimitedTurn, TransactionError> {
        self.turn(None).map(|(turn, _)| turn)
    }

    /// The turn of a transaction whose caller set `explicit`, and when that transaction ends. The
    /// turn has no deadline when none is in force besides `explicit`. A deadline that has passed
    /// refuses the transaction before it asks for a connection.
    pub(super) fn turn(
        &self,
        explicit: Option<Instant>,
    ) -> Result<(LimitedTurn, Option<Instant>), TransactionError> {
        let now = Instant::now();
        let limit = FenceCapture::current_for(self).and_then(|capture| capture.limit);
        let outer = TURN.try_with(|end| *end).ok().flatten();
        let (end, charge) = match (limit, outer) {
            (None, _) => (None, None),
            // The caller's own deadline replaces a limit that no other transaction shares.
            (Some(Limit::Each(_)), _) if explicit.is_some() => (None, None),
            (Some(Limit::Each(limit)), _) => (now.checked_add(limit), None),
            (Some(_), Some(end)) => (Some(end), None),
            (Some(Limit::Until { cutoff, .. }), None) => (Some(cutoff), None),
            (Some(Limit::Shared(budget)), None) => {
                let granted = budget.left().max(budget.minimum).min(budget.limit);
                (now.checked_add(granted), Some((budget, now)))
            }
        };
        let deadline = match (end, explicit) {
            (Some(end), Some(explicit)) => Some(end.min(explicit)),
            (end, explicit) => end.or(explicit),
        };
        if deadline.is_some_and(|deadline| deadline <= now) {
            return Err(TransactionError::DeadlinePassed);
        }
        let turn = LimitedTurn {
            deadline: end.and(deadline),
            charge,
        };
        Ok((turn, deadline))
    }

    /// Records a refusal for stale or revoked authority on the capture of this pool in force,
    /// if any. A refusal under the pool's own binding records nothing.
    pub(super) fn note_refused(&self) {
        let _ = CAPTURED.try_with(|capture| {
            if Arc::ptr_eq(&capture.slot, &self.fence) {
                capture.refused.store(true, Ordering::Release);
            }
        });
    }

    /// Captures this pool only when its armed binding agrees with the lease being admitted.
    pub fn capture_fence_for(&self, fence: &WriteFence) -> Option<FenceCapture> {
        let capture = self.capture_fence();
        matches!(&capture.binding, Binding::Armed(bound) if bound.as_ref() == fence)
            .then_some(capture)
    }

    /// The binding a transaction opened now runs under: the request's capture of this pool if
    /// one is in force, else the pool's current binding.
    pub(super) fn binding(&self) -> Binding {
        CAPTURED
            .try_with(|capture| {
                Arc::ptr_eq(&capture.slot, &self.fence).then(|| capture.binding.clone())
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| self.fence.current())
    }
}

#[cfg(test)]
#[path = "fence_tests.rs"]
mod tests;

#[cfg(test)]
mod write_fence_for_tests {
    use super::*;
    use crate::postgres_pool::PoolSettings;
    use std::time::Duration;

    fn pool() -> Pool {
        Pool::build(
            "postgresql://fixture@127.0.0.1:1/fixture",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-capture-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("build lazy fixture pool")
    }

    #[test]
    fn returns_the_current_armed_fence() {
        let fence = WriteFence::new("deployment", 1);
        let pool = pool().with_fence(fence.clone());
        assert_eq!(pool.capture_fence().write_fence_for(&pool).unwrap(), fence);
    }

    #[test]
    fn refuses_a_foreign_pool_with_the_same_fence() {
        let fence = WriteFence::new("deployment", 1);
        let original = pool().with_fence(fence.clone());
        let foreign = pool().with_fence(fence);
        assert!(matches!(
            original.capture_fence().write_fence_for(&foreign),
            Err(TransactionError::Unfenced)
        ));
    }

    #[test]
    fn refuses_a_dormant_capture_after_arming() {
        let pool = pool();
        let capture = pool.capture_fence();
        pool.rebind_fence(WriteFence::new("deployment", 1));
        assert!(matches!(
            capture.write_fence_for(&pool),
            Err(TransactionError::Unfenced)
        ));
    }

    #[test]
    fn refuses_a_revoked_binding() {
        let pool = pool().with_fence(WriteFence::new("deployment", 1));
        let capture = pool.capture_fence();
        pool.revoke_fence();
        assert!(matches!(
            capture.write_fence_for(&pool),
            Err(TransactionError::Stale(_))
        ));
        assert!(capture.refused());
    }

    #[test]
    fn refuses_an_old_binding_with_identical_fence_values() {
        let fence = WriteFence::new("deployment", 1);
        let pool = pool().with_fence(fence.clone());
        let capture = pool.capture_fence();
        pool.rebind_fence(fence);
        assert!(matches!(
            capture.write_fence_for(&pool),
            Err(TransactionError::Stale(_))
        ));
        assert!(capture.refused());
    }
}
