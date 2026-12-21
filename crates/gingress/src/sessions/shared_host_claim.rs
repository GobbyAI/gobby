//! The shared-worker claim for a Codex thread (session_claimant.py:411-516).
//!
//! A Codex thread that a hand-started TUI runs through the shared app-server worker has
//! its hooks sent by a child of that worker. The worker, which is the hook's
//! kernel-verified parent, is the thread's host. A start registers the thread to its
//! host. The first live host stands, and a start replaces it only after proving it
//! dead. A thread that a CLI runs its own hooks for is never a worker's: its live pin,
//! or its live row with no registration, refuses the worker's child. The host always
//! comes from the verified peer, never from the hook's payload.

use gobby_core::route_family::BoxFut;

use super::cli_claim::{ClaimRefusal, CliClaimStore, ProcessLiveness};
use super::coordinator::StartupKey;
use crate::pipeline::DispatchError;

/// A shared worker: its pid and that process's start time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkerHost {
    pub pid: u32,
    pub create_time: f64,
}

/// The thread registry's reads and writes, keyed by the thread on the hub machine.
pub trait ThreadHostRegistry: Send + Sync {
    /// The host the thread is registered to, if any.
    fn thread_host<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<WorkerHost>, DispatchError>>;

    /// Register `host` if the thread has no host, or if its host is still exactly
    /// `displaced`. Report whether this caller's write stands.
    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        host: WorkerHost,
        displaced: Option<WorkerHost>,
    ) -> BoxFut<'a, Result<bool, DispatchError>>;

    /// Refresh the entry if it still names exactly `host`. Report whether it did.
    fn refresh<'a>(
        &'a self,
        key: StartupKey<'a>,
        host: WorkerHost,
    ) -> BoxFut<'a, Result<bool, DispatchError>>;

    /// Drop the entry if it still names exactly `host`.
    fn unregister<'a>(
        &'a self,
        key: StartupKey<'a>,
        host: WorkerHost,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
}

/// A shared worker's hook as the door resolved it.
#[derive(Debug, Clone, Copy)]
pub struct SharedHostInput<'a> {
    pub key: StartupKey<'a>,
    /// Whether the hook starts the thread.
    pub start: bool,
    /// The verified peer's parent worker, or `None` when the peer names no start time.
    pub host: Option<WorkerHost>,
}

/// The reads and writes the decision needs.
#[derive(Clone, Copy)]
pub struct SharedHostPorts<'a> {
    pub store: &'a dyn CliClaimStore,
    pub liveness: &'a dyn ProcessLiveness,
    pub registry: &'a dyn ThreadHostRegistry,
}

/// What a shared worker's hook may do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SharedHostDecision {
    Refused(ClaimRefusal),
    /// A hook other than a start, from the thread's host or with no live holder: it runs,
    /// writes nothing, mints nothing and is never settled.
    Host(WorkerHost),
    /// A start registered to `host`: it runs, and its settlement may mint for `host`.
    Registered(WorkerHost),
}

/// Decide a shared worker's hook for its thread (session_claimant.py:411-516).
pub fn decide_shared_host<'a>(
    input: SharedHostInput<'a>,
    ports: SharedHostPorts<'a>,
) -> BoxFut<'a, Result<SharedHostDecision, DispatchError>> {
    let _ = (input, ports);
    todo!("GREEN 5152: decide_shared_host")
}

#[cfg(test)]
mod tests;
