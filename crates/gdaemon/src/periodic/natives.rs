//! The native steps bound before admission at each lease's start.

use std::io;
use std::sync::Arc;

use crate::periodic::registry::NativeStep;
use crate::periodic::sweep::{SWEEP_GROUP, SWEEP_STEP, SweepLauncher, SweepStep};

/// One native step: the loop-list step it runs, its group, and the family whose activity
/// gates its binding (`None`: no family gate).
pub struct NativeEntry {
    pub step: &'static str,
    pub group: &'static str,
    pub family: Option<&'static str>,
    pub construct: fn() -> io::Result<Arc<dyn NativeStep>>,
}

fn sweep_step() -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(SweepStep::new(SweepLauncher::production()?)))
}

/// Every native step, in the order they bind.
pub static NATIVE_STEPS: &[NativeEntry] = &[NativeEntry {
    step: SWEEP_STEP,
    group: SWEEP_GROUP,
    family: None,
    construct: sweep_step,
}];
