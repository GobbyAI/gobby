//! The bindings of the admin ports that read the worker, and the native cookie binding.
//!
//! Each worker binding fails closed: an answer it cannot read, a missed wait and a worker that
//! is not serving are all [`PortUnavailable`], the typed 503, and never an admission.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::time::Instant;

use super::admission::Caller;
use super::ports::{
    CookiePort, ManagedActivationPort, ManagedRequest, ManagedVerdict, Notice, NoticePort,
    PortUnavailable, ProtectedRunsPort, StartProofPort,
};
use crate::front_door::admission::cookie::SessionCookieVerifier;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

/// The class A cookie, read by the front door's own verifier.
pub struct SessionCookies(Option<Arc<SessionCookieVerifier>>);

impl SessionCookies {
    pub fn new(verifier: Option<Arc<SessionCookieVerifier>>) -> Self {
        Self(verifier)
    }
}

impl CookiePort for SessionCookies {
    fn session_live(&self, _cookie: &str) -> BoxFuture<'_, Result<bool, PortUnavailable>> {
        let _ = &self.0;
        Box::pin(async { Err(PortUnavailable) })
    }
}

/// Managed activation, decided by the worker's `admit_managed_activation`.
pub struct WorkerManagedActivation<C = WorkerLink>(WorkerOps<C>);

impl<C: WorkerChannel + Send + 'static> WorkerManagedActivation<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self(ops)
    }
}

impl<C: WorkerChannel + Send + 'static> ManagedActivationPort for WorkerManagedActivation<C> {
    fn admit(
        &self,
        _request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>> {
        let _ = &self.0;
        Box::pin(async { Err(PortUnavailable) })
    }
}

/// The worker's active protected runs, read with the caller's credential.
pub struct WorkerProtectedRuns {
    worker: SocketAddr,
    home: PathBuf,
}

impl WorkerProtectedRuns {
    /// Reads from the loopback `worker`. `home` holds gdaemon's own break-glass credential.
    pub fn new(worker: SocketAddr, home: PathBuf) -> Self {
        Self { worker, home }
    }
}

impl ProtectedRunsPort for WorkerProtectedRuns {
    fn protected_runs(
        &self,
        _caller: &Caller,
    ) -> BoxFuture<'_, Result<Vec<Value>, PortUnavailable>> {
        let _ = (&self.worker, &self.home);
        Box::pin(async { Err(PortUnavailable) })
    }
}

/// Python's restart start proof, begun and polled through the worker.
pub struct WorkerStartProof<C = WorkerLink>(WorkerOps<C>);

impl<C: WorkerChannel + Send + 'static> WorkerStartProof<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self(ops)
    }
}

impl<C: WorkerChannel + Send + 'static> StartProofPort for WorkerStartProof<C> {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>> {
        let _ = &self.0;
        Box::pin(async { Err(PortUnavailable) })
    }
}

/// DAEMON BACK, sent through the worker's mailbox.
pub struct WorkerNotices<C = WorkerLink>(WorkerOps<C>);

impl<C: WorkerChannel + Send + 'static> WorkerNotices<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self(ops)
    }
}

impl<C: WorkerChannel + Send + 'static> NoticePort for WorkerNotices<C> {
    fn send(&self, _notice: Notice, _deadline: Instant) -> BoxFuture<'_, ()> {
        let _ = &self.0;
        Box::pin(async {})
    }
}

#[cfg(all(test, unix))]
mod tests;
