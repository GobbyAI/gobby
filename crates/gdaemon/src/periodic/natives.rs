//! The native steps bound before admission at each lease's start.

use std::io;
use std::sync::Arc;

use gobby_core::write_fence::WriteFence;

use crate::periodic::registry::NativeStep;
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

/// Every native step, in the order they bind.
pub static NATIVE_STEPS: &[NativeEntry] = &[NativeEntry {
    step: SWEEP_STEP,
    group: SWEEP_GROUP,
    family: None,
    hub_only: false,
    construct: sweep_step,
}];
