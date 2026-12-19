//! The code-index periodic steps the daemon registers: the hourly maintenance pass with its
//! orphan sweep, and the projection sync worker. Dormant: each binds only while the
//! code-index family runs its Native backend and the owner's cut is active, and neither is
//! active on code defaults.
//!
//! Python ran both as daemon tasks (runner_startup_code_index.py:125-160); the maintenance
//! pass also holds the `code-index-maintenance` worker row.

use std::io;
use std::sync::Arc;

use gobby_code::node::hub::job_maintenance::{ProjectionTargets, clear_project_projections};
use gobby_core::periodic::{NativeContext, NativeStep};

use super::maintenance::ProjectionClear;

/// The family whose Native backend gates both steps (`CodeIndexFamily::name`).
pub const FAMILY: &str = "code_index";
/// The cut the loop list gives both steps.
pub const CUT: &str = "CP-WAVE3-CUT";
/// The existing worker row and step the maintenance pass overlays.
pub const MAINTENANCE_GROUP: &str = "code-index-maintenance";
pub const MAINTENANCE_STEP: &str = "code-index-maintenance";
/// The group the sync worker declares, and its one step.
pub const SYNC_GROUP: &str = "code-index-sync-worker";
pub const SYNC_STEP: &str = "code-index-sync-worker";

/// Accepts only [`CUT`]. It adds no second switch: the code-index family's Native backend
/// activates the cut.
pub fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

/// The in-process projection clear for one project id against `targets`. The error keeps
/// its full chain; the maintenance store redacts it before anything logs or records it.
pub fn projection_clear(database_url: String, targets: ProjectionTargets) -> ProjectionClear {
    Arc::new(move |project_id: &str| {
        clear_project_projections(&database_url, &targets, project_id)
            .map_err(|error| format!("{error:#}"))
    })
}

/// Builds the maintenance pass, its grant-issuing launch and its orphan sweep from the
/// lease's context.
pub fn maintenance_step(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Err(io::Error::other(
        "code-index maintenance registration is not built",
    ))
}

/// Builds the projection sync worker from the lease's context.
pub fn sync_step(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Err(io::Error::other(
        "code-index sync registration is not built",
    ))
}
