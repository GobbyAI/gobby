//! The installed help catalog: the router skill's `catalog.json` in the skills registry.

use gobby_core::postgres_pool::Pool;
use gobby_skills::registry::installed_bundled_file;

use super::super::compaction::router_source_path;

/// The installed router's help catalog, or `None` when it is missing or unreadable. There is no
/// filesystem fallback.
pub async fn installed_catalog(pool: &Pool) -> Option<String> {
    installed_bundled_file(pool, &router_source_path(), "catalog.json")
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(class = ?error.class(), "could not read the installed help catalog");
            None
        })
}
