//! The agent monitor's native credential rotation, gated on the runtime family.

use std::io;
use std::sync::Arc;

use super::natives::NativeContext;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

/// The loop-list step this replaces.
pub const ROTATION_STEP: &str = "credential-rotation";

struct RotationStep;

impl NativeStep for RotationStep {
    /// Not implemented yet.
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: false,
                error: Some("not implemented".to_owned()),
            }
        })
    }
}

/// Builds the step from the lease's context.
pub fn step(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(RotationStep))
}
