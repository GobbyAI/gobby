//! The agent monitor's native credential rotation, gated on the runtime family.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::write_fence::WriteFence;
use gobby_runtime::managed::rotate_due_on_hub;

use super::natives::NativeContext;
use super::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

/// The loop-list step this replaces.
pub const ROTATION_STEP: &str = "credential-rotation";

/// The cut that moves the rotation. CP-TEMPLATE-READS-CUT merged into it
/// (docs/port/map-v2.md:29), and the runtime family's Native backend is its activation
/// (docs/port/record.md:1825), so the family gate stays the rotation's only switch.
pub const ROTATION_CUT: &str = "CP-TEMPLATE-CLOSE-CUT";

/// The database URL holds a password, so the type has no `Debug`.
struct RotationStep {
    database_url: String,
    home: PathBuf,
    fence: Option<WriteFence>,
}

impl NativeStep for RotationStep {
    /// One sweep. A failed sweep is logged and the step still reports ok, as the monitor's
    /// callback swallows the error in Python, so the steps after it run.
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let database_url = self.database_url.clone();
        let home = self.home.clone();
        let fence = self.fence.clone();
        Box::pin(async move {
            if let Err(error) = rotate_due_on_hub(&database_url, &home, fence.as_ref()).await {
                tracing::error!(
                    target: "gobby.lifecycle",
                    "managed credential rotation sweep failed: {error}"
                );
            }
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

/// Builds the step from the lease's context.
pub fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(RotationStep {
        database_url: context.database_url.to_owned(),
        home: context.home.to_owned(),
        fence: context.fence.cloned(),
    }))
}

/// Accepts only [`ROTATION_CUT`]. It adds no second switch: the runtime family's Native
/// backend activates the cut.
pub fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == ROTATION_CUT
}
