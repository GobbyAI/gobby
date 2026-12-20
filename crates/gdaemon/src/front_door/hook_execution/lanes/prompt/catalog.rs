//! The installed help catalog: the router skill's `catalog.json` in the skills registry.

use gobby_core::postgres_pool::Pool;

/// The installed router's help catalog, or `None` when it is missing or unreadable. There is no
/// filesystem fallback.
pub async fn installed_catalog(_pool: &Pool) -> Option<String> {
    None
}
