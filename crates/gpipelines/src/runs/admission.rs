use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use tokio::sync::watch;

use crate::executions::check_lease;

use super::RunControl;

pub(super) struct Admission(Mutex<Epoch>);

struct Epoch {
    bound: Option<FenceCapture>,
    accepting: bool,
    work: watch::Sender<Work>,
}

#[derive(Default)]
struct Work {
    pending: usize,
    aborting: bool,
}

pub(crate) struct MutationPermit {
    fence: FenceCapture,
    work: watch::Sender<Work>,
}

fn closed() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Pipeline runtime is shutting down",
    )
}

impl Epoch {
    fn new(bound: Option<FenceCapture>) -> Self {
        Self {
            bound,
            accepting: true,
            work: watch::Sender::new(Work::default()),
        }
    }

    fn capture(&self, pool: &Pool) -> Result<FenceCapture, DomainError> {
        let fence = pool.effective_capture();
        check_lease(pool, &fence)?;
        if let Some(bound) = &self.bound {
            check_lease(pool, bound)?;
        }
        Ok(fence)
    }
}

impl Admission {
    pub(super) fn new(bound: Option<FenceCapture>) -> Self {
        Self(Mutex::new(Epoch::new(bound)))
    }

    fn epoch(&self) -> MutexGuard<'_, Epoch> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn capture(&self, pool: &Pool) -> Result<FenceCapture, DomainError> {
        self.epoch().capture(pool)
    }

    fn admit(&self, pool: &Pool) -> Result<MutationPermit, DomainError> {
        let epoch = self.epoch();
        if !epoch.accepting {
            return Err(closed());
        }
        let fence = epoch.capture(pool)?;
        epoch.work.send_modify(|work| work.pending += 1);
        Ok(MutationPermit {
            fence,
            work: epoch.work.clone(),
        })
    }

    fn close(&self) -> watch::Receiver<Work> {
        let mut epoch = self.epoch();
        epoch.accepting = false;
        epoch.work.subscribe()
    }

    fn abort(&self) {
        let mut epoch = self.epoch();
        epoch.accepting = false;
        epoch.work.send_modify(|work| work.aborting = true);
    }

    fn reopen(&self, pool: &Pool) {
        let mut epoch = self.epoch();
        epoch.work.send_modify(|work| work.aborting = true);
        let bound = epoch.bound.as_ref().map(|_| pool.capture_fence());
        *epoch = Epoch::new(bound);
    }
}

impl MutationPermit {
    pub(crate) async fn scope<T, E>(
        self,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E>
    where
        E: From<DomainError>,
    {
        let mut work = self.work.subscribe();
        tokio::select! {
            biased;
            _ = work.wait_for(|work| work.aborting) => Err(closed().into()),
            result = self.fence.clone().scope(operation) => result,
        }
    }
}

impl Drop for MutationPermit {
    fn drop(&mut self) {
        self.work.send_modify(|work| work.pending -= 1);
    }
}

impl RunControl {
    pub(crate) fn admit_mutation(&self) -> Result<MutationPermit, DomainError> {
        self.admission.admit(&self.pool)
    }

    /// Admit new mutations under the writer fence the serving owner just bound.
    pub fn start_serving(&self) {
        self.admission.reopen(&self.pool);
    }

    /// Close intake while the existing writer fence remains live for admitted work.
    pub fn close_admission(&self) {
        drop(self.admission.close());
    }

    pub(super) async fn drain_mutations(&self) {
        let _ = self
            .admission
            .close()
            .wait_for(|work| work.pending == 0)
            .await;
    }

    /// Interrupt pending operations at lease loss or the end of the shutdown budget.
    pub fn abort_admitted(&self) {
        self.admission.abort();
        for run in super::lock(&self.active).values() {
            run.task.abort();
        }
    }
}
