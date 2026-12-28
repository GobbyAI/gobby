//! The Rust-mode teardown bounds: T1 to T4 of a committed stop.

use anyhow::Result;
use tokio::time::{Duration, Instant};

use super::BackendSupervisor;
use super::monitor::Pulse;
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

    /// T1: settles the heartbeat in flight. Cut at its end, it leaves the heartbeat to the
    /// pulse's drop and to the loss that is published before the release. After a stop's
    /// periodic cut, `cut_end` is that cut's T1 end and the settle ends by it too, so one T1
    /// deadline covers the join and the settle and a late cut leaves T2 to T4 their time (J18).
    pub(super) async fn settle_pulse(&self, pulse: &mut Pulse<'_>, cut_end: Option<Instant>) {
        let end = match (self.teardown_end(T1_JOBS), cut_end) {
            (Some(end), Some(cut_end)) => Some(end.min(cut_end)),
            (end, cut_end) => end.or(cut_end),
        };
        report_settle(by_end(end, pulse.settle_for_transition()).await);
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
                tracing::warn!(target: "gobby.lifecycle", class = %crate::lease::failure_class(&error), "lease not released");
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
            tracing::warn!(target: "gobby.lifecycle", class = %crate::lease::failure_class(&error), "backend lease lost before release");
        }
        None => {
            tracing::warn!(
                target: "gobby.lifecycle",
                "the heartbeat settle exceeded its teardown allocation"
            );
        }
    }
}
