//! The native steps bound before admission at each lease's start.

use std::io;
use std::path::Path;
use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;

use crate::periodic::agent_monitor;
use crate::periodic::registry::{NativeFuture, NativeOutcome, NativeStep, NativeStop};
use crate::periodic::runtime_rotation::{self, ROTATION_STEP};
use crate::periodic::sweep::{SWEEP_GROUP, SWEEP_STEP, SweepLauncher, SweepStep};

/// What a lease gives each native step's constructor.
pub struct NativeContext<'a> {
    /// The daemon's own database URL.
    pub database_url: &'a str,
    /// The daemon's home.
    pub home: &'a Path,
    /// The lease lifetime's write fence, which the step's writes run under.
    pub fence: Option<&'a WriteFence>,
    /// The shared serve pool for steps that use a native family store.
    pub serve_pool: Option<&'a Arc<Pool>>,
}

/// One native step: the loop-list step it runs, its group, the family whose activity gates
/// its binding (`None`: no family gate), and whether it binds only on a hub.
pub struct NativeEntry {
    pub step: &'static str,
    pub group: &'static str,
    pub family: Option<&'static str>,
    /// Binds only when the lease is a hub; on a node the step stays unbound, so the worker
    /// keeps it and applies its own hub-only rule.
    pub hub_only: bool,
    /// Builds the step from the lease's context.
    pub construct: fn(&NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>>,
}

fn sweep_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(SweepStep::new(SweepLauncher::production(
        context.database_url,
        context.fence.cloned(),
    )?)))
}

pub const LOOP_PROGRESS_CLEANUP: &str = "loop-progress-cleanup";

struct LoopProgressCleanup(Arc<Pool>);

impl NativeStep for LoopProgressCleanup {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let pool = Arc::clone(&self.0);
        Box::pin(async move {
            let cutoff = Utc::now() - TimeDelta::days(7);
            match gobby_sessions::progress::prune_older_than(&pool, cutoff).await {
                Ok(deleted) => {
                    if deleted > 0 {
                        tracing::info!(deleted, "pruned old loop progress events");
                    }
                    NativeOutcome {
                        ok: true,
                        error: None,
                    }
                }
                Err(error) => NativeOutcome {
                    ok: false,
                    error: Some(error.to_string()),
                },
            }
        })
    }
}

fn progress_cleanup(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let pool = context
        .serve_pool
        .ok_or_else(|| io::Error::other("Sessions serve pool is unavailable"))?;
    Ok(Arc::new(LoopProgressCleanup(Arc::clone(pool))))
}

pub(super) const DEFINITION_PURGE: &str = "soft-deleted-definition-purge";

fn definition_purge(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let pool = crate::native_pools::build_set(context.database_url, false, context.fence)
        .map_err(io::Error::other)?
        .active;
    if context.fence.is_none() {
        pool.revoke_fence();
    }
    Ok(Arc::new(DefinitionPurge(Arc::new(pool))))
}

struct DefinitionPurge(Arc<Pool>);

impl NativeStep for DefinitionPurge {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let pool = Arc::clone(&self.0);
        Box::pin(async move {
            gobby_templates::retention::purge_expired(&pool, |kind, error| {
                let error = anyhow::Error::from(error);
                tracing::error!(target: "gobby.templates", %kind, error = %format_args!("{error:#}"), "Failed to purge soft-deleted definitions");
            })
            .await;
            NativeOutcome {
                ok: true,
                error: None,
            }
        })
    }
}

/// Every native step, in the order they bind.
pub static NATIVE_STEPS: &[NativeEntry] = &[
    NativeEntry {
        step: SWEEP_STEP,
        group: SWEEP_GROUP,
        family: None,
        hub_only: false,
        construct: sweep_step,
    },
    NativeEntry {
        step: ROTATION_STEP,
        group: agent_monitor::GROUP,
        family: Some("runtime"),
        hub_only: false,
        construct: runtime_rotation::step,
    },
    NativeEntry {
        step: LOOP_PROGRESS_CLEANUP,
        group: LOOP_PROGRESS_CLEANUP,
        family: Some("sessions"),
        hub_only: true,
        construct: progress_cleanup,
    },
    NativeEntry {
        step: DEFINITION_PURGE,
        group: "session-expire",
        family: Some(gobby_templates::ROUTE_FAMILY),
        hub_only: true,
        construct: definition_purge,
    },
];
