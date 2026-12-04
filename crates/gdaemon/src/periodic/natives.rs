//! The native steps bound before admission at each lease's start.

use std::io;
use std::sync::Arc;

use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};

use crate::periodic::registry::{NativeFuture, NativeOutcome, NativeStep, NativeStop};
use crate::periodic::sweep::{SWEEP_GROUP, SWEEP_STEP, SweepLauncher, SweepStep};

/// One native step: the loop-list step it runs, its group, the family whose activity gates
/// its binding (`None`: no family gate), and whether it binds only on a hub.
pub struct NativeEntry {
    pub step: &'static str,
    pub group: &'static str,
    pub family: Option<&'static str>,
    /// Binds only when the lease is a hub; on a node the step stays unbound, so the worker
    /// keeps it and applies its own hub-only rule.
    pub hub_only: bool,
    /// Builds the step over the daemon's own database URL and the lease lifetime's write
    /// fence, which its writes run under.
    pub construct: ConstructNative,
}

/// Builds one native step over a database URL and an optional write fence.
pub type ConstructNative = fn(&str, Option<&WriteFence>) -> io::Result<Arc<dyn NativeStep>>;

fn sweep_step(database_url: &str, fence: Option<&WriteFence>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(SweepStep::new(SweepLauncher::production(
        database_url,
        fence.cloned(),
    )?)))
}

pub(super) const DEFINITION_PURGE: &str = "soft-deleted-definition-purge";

fn definition_purge(
    database_url: &str,
    fence: Option<&WriteFence>,
) -> io::Result<Arc<dyn NativeStep>> {
    let pool = crate::native_pools::build_set(database_url, false, fence)
        .map_err(io::Error::other)?
        .active;
    if fence.is_none() {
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
        step: DEFINITION_PURGE,
        group: "session-expire",
        family: Some(gobby_templates::ROUTE_FAMILY),
        hub_only: true,
        construct: definition_purge,
    },
];
