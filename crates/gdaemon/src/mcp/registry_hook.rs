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
use gobby_tasks::mcp::{Fragment, Slot, compose, read_fragments};

use crate::front_door::sessions;

/// What the production composer hands its contributors. A contributor that needs more
/// adds a field here in its own commit.
pub struct ServeDeps {
    pub pool: Arc<Pool>,
}

/// The native tool families of the production gateway, in listing order.
pub fn production_families(deps: &ServeDeps) -> Vec<Box<dyn ToolFamily>> {
    let mut fragments = read_fragments(Arc::clone(&deps.pool));
    fragments.push(Fragment {
        slot: Slot::HubCrossProjectSessions,
        family: Box::new(sessions::hub_tools(&deps.pool)),
    });
    let mut families = compose(fragments);
    families.push(Box::new(sessions::tools(&deps.pool)));
    families
}

/// The production registry: `production_families` compiled by `ToolRegistry::new`.
pub fn production_registry(deps: &ServeDeps) -> Result<ToolRegistry, RegistryError> {
    ToolRegistry::new(production_families(deps))
}
