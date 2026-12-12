//! Shared services for the native rule listings.

use std::sync::Arc;

use gobby_core::family::Extensions;
use gobby_core::mcp::ToolFamily;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::ports::DefinitionCapabilities;
use gobby_templates::rule_digest::compute_definition_hash;
use gobby_templates::sync::rules::bundled_rule_template_hash;

mod rule_store;
pub(crate) mod rules;
mod session_tools;
mod tools;
mod views;

/// `_rule_has_drift`: whether a bundled template's body differs from the row's. A custom
/// row has no template.
fn template_update(row: &rule_store::RuleRow) -> bool {
    if row.source == "custom" {
        return false;
    }
    let Some(template) = bundled_rule_template_hash(&row.name) else {
        return false;
    };
    // `has_drift` hashes `json.dumps` of the stored body, `null` when there is none. Stored
    // jsonb text always parses, so a hash failure counts as a difference.
    let stored = row.definition.as_deref().unwrap_or("null");
    compute_definition_hash(stored).ok().as_deref() != Some(template)
}

pub(crate) struct RuleServices(Arc<Pool>);

impl RuleServices {
    fn pool(&self) -> &Pool {
        &self.0
    }
}

/// The serve-bag wrapper the route family reads its `RuleServices` from.
pub(crate) struct RuleServicesBag(pub(crate) Arc<RuleServices>);

/// The rule registry's contribution to the production gateway: the rule tools, sharing
/// their services with the routes through `services`.
pub fn contribute(pool: Arc<Pool>, services: &mut Extensions) -> Box<dyn ToolFamily> {
    let shared = Arc::new(RuleServices(pool));
    services.insert(RuleServicesBag(Arc::clone(&shared)));
    Box::new(tools::RuleTools(shared))
}

/// Contribute the dormant top-level session-variable tools to the gateway registry.
pub fn contribute_session_tools(
    pool: Arc<Pool>,
    definitions: Arc<dyn DefinitionCapabilities>,
) -> Box<dyn ToolFamily> {
    Box::new(session_tools::SessionTools { pool, definitions })
}
