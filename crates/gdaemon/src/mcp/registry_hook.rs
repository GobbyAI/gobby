//! The one ordered place native tool families join the production gateway registry.
//!
//! `production_families` is the composer. Its `Vec` position is the contract: within a
//! server, `ToolRegistry::new` lists a family's tools after every earlier family's
//! tools, so discovery order is exactly this order. A chunk that contributes native tools
//! adds one line here, at the position its plan names, in its own commit. No second
//! composer exists. Rename or reorder a line only together with its owner.

use std::sync::Arc;

use gobby_core::family::Extensions;
use gobby_core::mcp::{RegistryError, ToolFamily, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_tasks::mcp::{compose, read_fragments, write_fragments};

/// What the production composer hands its contributors. A contributor that needs more
/// adds a field here in its own commit.
pub struct ServeDeps<'a> {
    pub pool: Arc<Pool>,
    /// The bag that becomes every route family's `FamilyContext` extensions.
    ///
    /// A tool family that shares a service with its routes builds the service once, keeps an
    /// `Arc` of it, and inserts the same `Arc` here inside a wrapper type the family owns; a
    /// route reads it back with `FamilyContext::extension::<Wrapper>()`. The bag holds one
    /// value per type, so a second insert of the same type replaces the first: always insert
    /// a named wrapper, never a bare `Arc<Pool>` or other shared type. A service that can
    /// only be built after the registry (one that needs the registry itself) goes in as a
    /// holder such as `Arc<OnceLock<Service>>` that serve fills once it exists.
    pub services: &'a mut Extensions,
}

/// The native tool families of the production gateway, in listing order.
pub fn production_families(deps: &mut ServeDeps<'_>) -> Vec<Box<dyn ToolFamily>> {
    // Python registers each write before the reads of its slot (create_task before
    // get_task, add_dependency before get_dependency_tree).
    let mut tasks = write_fragments(Arc::clone(&deps.pool));
    tasks.extend(read_fragments(Arc::clone(&deps.pool)));
    compose(tasks)
}

/// The production registry: `production_families` compiled by `ToolRegistry::new`.
pub fn production_registry(deps: &mut ServeDeps<'_>) -> Result<ToolRegistry, RegistryError> {
    ToolRegistry::new(production_families(deps))
}
