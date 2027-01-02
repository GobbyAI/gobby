//! Shared services for the native rule and workflow tools.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::mcp::ToolFamily;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::ports::DefinitionCapabilities;
use gobby_templates::rule_digest::compute_definition_hash;
use gobby_templates::sync::rules::bundled_rule_template_hash;

mod agent_evaluation;
pub use agent_evaluation::evaluate_installed_agent;
mod exports;
pub(crate) mod rule_store;
pub(crate) mod rules;
mod session_tools;
mod tools;
mod validation;
mod variable_store;
mod variables;
mod views;
mod write_tools;

#[cfg(feature = "test-support")]
pub use variables::test_support as variable_test_support;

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

/// Server and tool names visible to workflow linting in one project.
#[derive(Default)]
pub struct AgentMcpInventory {
    pub servers: BTreeSet<String>,
    pub tools: BTreeMap<String, BTreeSet<String>>,
}

impl AgentMcpInventory {
    /// Add internal server names and replace external tool lists for colliding servers.
    pub fn with_internal(mut self, internal: Self) -> Self {
        self.servers.extend(internal.servers);
        self.tools.extend(internal.tools);
        self
    }
}

/// Read-only inventory lookup. Its callers supply a verified project ID.
pub trait AgentMcpInventoryReader: Send + Sync {
    fn read<'a>(&'a self, project_id: &'a str) -> BoxFut<'a, Result<AgentMcpInventory, String>>;
}

/// Services shared by the rule and workflow tool family and its routes.
pub struct RuleServices {
    pool: Arc<Pool>,
    agent_mcp_inventory: Option<Arc<dyn AgentMcpInventoryReader>>,
    export_home: OnceLock<PathBuf>,
    exports: exports::Coordinator,
}

impl RuleServices {
    fn pool(&self) -> &Pool {
        &self.pool
    }

    async fn rule_by_name(
        &self,
        name: &str,
        project: Option<&str>,
    ) -> Result<Option<rule_store::RuleRow>, rule_store::ReadError> {
        self.pool()
            .transaction(None, async |txn| {
                rule_store::by_name(txn, name, project).await
            })
            .await
    }

    pub fn agent_mcp_inventory(&self) -> Option<&dyn AgentMcpInventoryReader> {
        self.agent_mcp_inventory.as_deref()
    }
}

/// The serve-bag wrapper the route family reads its `RuleServices` from.
pub(crate) struct RuleServicesBag(pub(crate) Arc<RuleServices>);

/// Bind the export home from the daemon context before the registry accepts calls.
pub fn bind_export_home(context: &FamilyContext) {
    if let Some(services) = context.extension::<RuleServicesBag>() {
        let _ = services.0.export_home.set(context.home().to_path_buf());
    }
}

/// Read the effective global declarations for a typed proxy hook handler.
pub async fn global_proxy_hook_state(pool: &Pool, handler: &str) -> Result<Option<bool>, String> {
    rules::mutations::global_proxy_hook_state(pool, handler)
        .await
        .map_err(rules::mutations::Failure::message)
}

/// Update effective global declarations for a typed proxy hook handler.
pub async fn set_global_proxy_hook_state(
    pool: &Pool,
    handler: &str,
    enabled: bool,
) -> Result<bool, String> {
    rules::mutations::set_global_proxy_hook_state(pool, handler, enabled)
        .await
        .map_err(rules::mutations::Failure::message)
}

/// The rule registry's contribution to the production gateway: the rule tools, sharing
/// their services with the routes through `services`.
pub fn contribute(pool: Arc<Pool>, services: &mut Extensions) -> Box<dyn ToolFamily> {
    contribute_with_agent_inventory(pool, services, None)
}

/// Supply the read-only inventory used by agent evaluation.
pub fn contribute_with_agent_inventory(
    pool: Arc<Pool>,
    services: &mut Extensions,
    agent_mcp_inventory: Option<Arc<dyn AgentMcpInventoryReader>>,
) -> Box<dyn ToolFamily> {
    let shared = Arc::new(RuleServices {
        pool,
        agent_mcp_inventory,
        export_home: OnceLock::new(),
        exports: exports::Coordinator::default(),
    });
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
