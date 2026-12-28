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
use gobby_workflows::event::SessionSource;

use super::cli_claim::{ClaimRefusal, CliClaimStore, ProcessLiveness, create_time_matches};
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
    Box::pin(async move {
        let SharedHostInput { key, start, host } = input;
        let Some(mut host) = host.filter(|_| key.source == SessionSource::Codex) else {
            return Ok(SharedHostDecision::Refused(
                ClaimRefusal::ClaimantUnverified,
            ));
        };
        if live_pin(ports, key).await? {
            return Ok(refuse("a live CLI pinned it", key));
        }
        let stored = ports.registry.thread_host(key).await?;
        if let Some(stored) = stored
            && stored.pid == host.pid
            && create_time_matches(stored.create_time, host.create_time)
        {
            // The registered worker itself, its start time stored at the precision it was read.
            host = stored;
        }
        let mut displaced = None;
        match stored {
            None => {
                if ports.store.live_terminal(key).await?.is_some() {
                    return Ok(refuse("its live row was never registered to a worker", key));
                }
            }
            Some(stored) if stored != host => {
                if !ports.liveness.is_dead(stored.pid, Some(stored.create_time)) {
                    return Ok(refuse("another live worker or CLI holds it", key));
                }
                displaced = Some(stored);
            }
            Some(_) => {}
        }
        if !start {
            return Ok(SharedHostDecision::Host(host));
        }
        register(ports, key, host, displaced, stored.is_none()).await
    })
}

/// Register a start's thread before its handler runs, then check again what it wrote
/// (session_claimant.py:474-516). A CLI may have pinned the thread, or pinned it and created
/// its row, since the reads above: the write is then withdrawn and the start refused.
async fn register(
    ports: SharedHostPorts<'_>,
    key: StartupKey<'_>,
    host: WorkerHost,
    displaced: Option<WorkerHost>,
    new: bool,
) -> Result<SharedHostDecision, DispatchError> {
    let registered = if new || displaced.is_some() {
        ports.registry.register(key, host, displaced).await?
    } else {
        ports.registry.refresh(key, host).await?
    };
    if !registered {
        return Ok(refuse("another worker registered it first", key));
    }
    let seat_pinned = live_pin(ports, key).await?;
    let seat_row = new && ports.store.live_terminal(key).await?.is_some();
    if seat_pinned || seat_row {
        ports.registry.unregister(key, host).await?;
        return Ok(refuse("a CLI took the thread meanwhile", key));
    }
    Ok(SharedHostDecision::Registered(host))
}

/// Whether the thread's startup mark pins a CLI that is not proven dead.
async fn live_pin(ports: SharedHostPorts<'_>, key: StartupKey<'_>) -> Result<bool, DispatchError> {
    Ok(ports.store.startup_pin(key).await?.is_some_and(|pin| {
        !ports
            .liveness
            .is_dead(pin.cli_pid, Some(pin.cli_create_time))
    }))
}

fn refuse(reason: &str, key: StartupKey<'_>) -> SharedHostDecision {
    tracing::warn!(
        source = key.source.as_str(),
        external_id = crate::log_identifier(key.external_id),
        reason,
        "Machine hook refused"
    );
    SharedHostDecision::Refused(ClaimRefusal::ClaimantMismatch)
}

#[cfg(test)]
mod tests;
