//! The native steps bound before admission at each lease's start (R4-22, R4-44).

use std::io;
use std::sync::Arc;

use crate::periodic::registry::NativeStep;

/// One native step: the loop-list step it runs, its group, and the family whose activity
/// gates its binding (`None`: no family gate).
pub struct NativeEntry {
    pub step: &'static str,
    pub group: &'static str,
    pub family: Option<&'static str>,
    pub construct: fn() -> io::Result<Arc<dyn NativeStep>>,
}

/// Every native step, in the order they bind.
pub static NATIVE_STEPS: &[NativeEntry] = &[];
