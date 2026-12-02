//! The Rust-mode teardown bounds: T1 to T4 of a committed stop.

use anyhow::Result;
use tokio::time::{Duration, Instant};

use super::monitor::Pulse;
use super::{BackendSupervisor, LeaseScoped, SupervisorExit};
use crate::lifecycle::stop::budget::{T1_JOBS, T2_LEASE, by_end};

impl BackendSupervisor {
    /// When a teardown phase that starts now and is allocated `allocation` ends: None without a
    /// committed stop, whose teardown is unbounded.
    pub(crate) fn teardown_end(&self, allocation: Duration) -> Option<Instant> {
        let budget = *self.stop.exit_intent().borrow();
        budget.map(|budget| (Instant::now() + allocation).min(budget.teardown))
    }

    /// Logs a committed stop's teardown phase at its end.
    pub(crate) fn teardown_phase(&self, name: &str) {
        self.stop.teardown_phase(name);
    }

    /// T1: ends `scoped` beside the heartbeat, then settles the heartbeat in flight. Cut at its
    /// end, it leaves the heartbeat to the pulse's drop and the leased jobs to the loss that is
    /// published before the release.
    pub(super) async fn end_scoped(
        &self,
        pulse: &mut Pulse<'_>,
        scoped: &mut impl LeaseScoped,
        exit: Option<SupervisorExit>,
    ) {
        let end = self.teardown_end(T1_JOBS);
        let work = async {
            pulse.through(exit, scoped.end(exit)).await;
            // No heartbeat is left in flight past this point, on any exit.
            pulse.settle().await
        };
        report_settle(by_end(end, work).await);
        self.teardown_phase("jobs_ended");
    }

    /// T1 of a lifetime that admitted nothing: settles the heartbeat in flight.
    pub(super) async fn settle_pulse(&self, pulse: &mut Pulse<'_>) {
        let end = self.teardown_end(T1_JOBS);
        report_settle(by_end(end, pulse.settle()).await);
        self.teardown_phase("jobs_ended");
    }

    /// T2: releases the lease. A committed stop's release that reaches its end is logged and
    /// left: Postgres ends the session's lock with its connection.
    pub(super) async fn release_lease(&self) -> Result<()> {
        let released = self.end_lease().await;
        self.teardown_phase("lease_released");
        released
    }

    async fn end_lease(&self) -> Result<()> {
        let Some(lease) = &self.lease else {
            return Ok(());
        };
        let Some(end) = self.teardown_end(T2_LEASE) else {
            let mut guard = self.lock_lease(lease, self.config.lease_lock_limit).await?;
            return guard.release().await;
        };
        let limit = end.saturating_duration_since(Instant::now());
        let mut guard = match self.lock_lease(lease, limit).await {
            Ok(guard) => guard,
            Err(error) => {
                tracing::warn!(target: "gobby.lifecycle", "lease not released: {error:#}");
                return Ok(());
            }
        };
        // The release owns the dedicated connection, so a cut release drops it.
        match by_end(Some(end), guard.release()).await {
            Some(released) => released,
            None => {
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "lease release exceeded its teardown allocation"
                );
                Ok(())
            }
        }
    }
}

fn report_settle(settled: Option<Result<()>>) {
    match settled {
        Some(Ok(())) => {}
        Some(Err(error)) => {
            tracing::warn!(target: "gobby.lifecycle", "backend lease lost before release: {error:#}");
        }
        None => {
            tracing::warn!(
                target: "gobby.lifecycle",
                "lease-scoped end exceeded its teardown allocation"
            );
        }
    }
}
