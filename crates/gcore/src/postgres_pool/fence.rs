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
use std::sync::{Arc, PoisonError, RwLock};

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
    }
}

tokio::task_local! {
    static CAPTURED: FenceCapture;
}

/// One pool's binding as a request saw it at admission.
#[derive(Clone, Debug)]
pub struct FenceCapture {
    slot: Arc<FenceSlot>,
    binding: Binding,
    /// Set once a transaction this capture bound is refused for stale or revoked authority;
    /// shared by clones and never reset.
    refused: Arc<AtomicBool>,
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
    pub async fn scope<F: Future>(self, work: F) -> F::Output {
        CAPTURED.scope(self, work).await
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
        }
    }

    /// Whether the capture in force on this task, if any, saw such a refusal.
    pub fn current_refused() -> bool {
        Self::current().is_some_and(|capture| capture.refused())
    }

    /// `work` carrying the capture in force on this task, if any, for `tokio::spawn`: a task
    /// spawned from a request keeps the binding the request entered with.
    pub fn carry<F: Future>(work: F) -> impl Future<Output = F::Output> {
        let capture = Self::current();
        async move {
            match capture {
                Some(capture) => capture.scope(work).await,
                None => work.await,
            }
        }
    }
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
        }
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
