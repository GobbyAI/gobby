//! The one ordered place native tool families join the production gateway registry.
//!
//! `production_families` is the composer. Its `Vec` position is the contract: within a
//! server, `ToolRegistry::new` lists a family's tools after every earlier family's
//! tools, so discovery order is exactly this order. A chunk that contributes native tools
//! adds one line here, at the position its plan names, in its own commit. No second
//! composer exists. Rename or reorder a line only together with its owner.

use std::sync::Arc;

use gobby_core::mcp::{RegistryError, ToolFamily, ToolRegistry};
use gobby_core::postgres_pool::Pool;

#[cfg(unix)]
use crate::lifecycle::worker_ops::WorkerOps;

/// What the production composer hands its contributors. A contributor that needs more
/// adds a field here in its own commit.
pub struct ServeDeps {
    pub pool: Arc<Pool>,
    #[cfg(unix)]
    pub worker_ops: WorkerOps,
}

/// The native tool families of the production gateway, in listing order.
pub fn production_families(deps: &ServeDeps) -> Vec<Box<dyn ToolFamily>> {
    #[cfg(unix)]
    return vec![crate::terminal_tools::family(
        Arc::clone(&deps.pool),
        deps.worker_ops.clone(),
    )];
    #[cfg(not(unix))]
    let _ = deps;
    #[cfg(not(unix))]
    Vec::new()
}

/// The production registry: `production_families` compiled by `ToolRegistry::new`.
pub fn production_registry(deps: &ServeDeps) -> Result<ToolRegistry, RegistryError> {
    ToolRegistry::new(production_families(deps))
}
