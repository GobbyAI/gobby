//! Dormant Memory background fixture entry points.

use gobby_core::family::FamilyContext;

use crate::graph::GraphQueue;

/// Runs one fixture pass through the Memory recovery and lease admission gate.
#[doc(hidden)]
pub async fn run_graph_queue_fixture(
    _context: &FamilyContext,
    _queue: &GraphQueue,
) -> Result<usize, &'static str> {
    Ok(0)
}
