//! Dormant owner binding for managed resume finalization.

use gobby_agents::runs::RunRowRead;
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::managed::{FinalizationFailure, ManagedRunOwner, ManagedRunState},
};

use crate::lifecycle::{
    worker_channel::WorkerLink, worker_handshake::WorkerChannel, worker_ops::WorkerOps,
};

pub struct ManagedResumeOwner<'a, C = WorkerLink> {
    _pool: &'a Pool,
    _runs: &'a dyn RunRowRead,
    _worker: &'a WorkerOps<C>,
}

impl<'a, C> ManagedResumeOwner<'a, C> {
    pub fn new(pool: &'a Pool, runs: &'a dyn RunRowRead, worker: &'a WorkerOps<C>) -> Self {
        Self {
            _pool: pool,
            _runs: runs,
            _worker: worker,
        }
    }
}

impl<C: WorkerChannel + Send + 'static> ManagedRunOwner for ManagedResumeOwner<'_, C> {
    fn read_run<'a>(
        &'a self,
        _run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>> {
        Box::pin(async {
            Err(DispatchError::ManagedRunRetryable {
                reason: "managed hook run is not durable yet".into(),
            })
        })
    }

    fn finalize_resume<'a>(
        &'a self,
        _original_run_id: &'a str,
        _successor_run_id: &'a str,
        _child_session_id: &'a str,
    ) -> BoxFut<'a, Result<(), FinalizationFailure>> {
        Box::pin(async {
            Err(FinalizationFailure {
                error_class: "unavailable",
            })
        })
    }
}

#[cfg(test)]
mod tests;
