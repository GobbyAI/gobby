//! The route-family registry: the one list gdaemon composes its route families from.
//!
//! A family is registered by adding one line to [`FAMILIES`]. [`surfaces`] lists the
//! native surfaces the front door claims, and [`selectable`] lists the families the
//! front door may route to for a given pool.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use gobby_agents::attention_family::MountedAttention;
use gobby_agents::{AGENTS, CHECKOUTS};
use gobby_ai::{AI, AI_EMBEDDING_SWITCH, PROVIDERS};
use gobby_chat::CHAT;
use gobby_codeindex::CodeIndexFamily;
use gobby_comms::family::COMMS;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{FamilyContext, lifecycle::ActivationEntry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_cron::family::CRON;
use gobby_ingress::family::HooksFamily;
use gobby_ingress::webhooks::WebhooksFamily;
use gobby_memory::MEMORY;
use gobby_obs::OBS;
use gobby_obs::feedback::http::FeedbackFamily;
use gobby_projects::PROJECTS;
use gobby_runtime::{RUNTIME_SIGNED, RuntimeFamily};
use gobby_sessions::SESSIONS;
use gobby_skills::family::SKILLS;
use gobby_source::SOURCE_CONTROL;
use gobby_templates::http::TemplatesFamily;
use gobby_voice::VOICE;
use gobby_workflows::RULES;
use gobby_workflows::condition::regex_specs::cap_patterns;

#[cfg(any(unix, windows))]
use super::surfaces::{LeaseAdminFamily, TerminalWriteFamily};
use super::surfaces::{
    MachinesFamily, NodeChannelFamily, NodeInternalFamily, RuntimeChallengeFamily, WsBridgeFamily,
    WsNativeFamily,
};
use super::{FrontDoorState, health::HealthFamily, nodehub::NodeHubFamily, routes::TerminalFamily};
use crate::admin_lifecycle::AdminLifecycleFamily;
use crate::auth_family::AUTH;
use crate::startup::family::StartupProgressFamily;
use crate::ui_serving::UI;

#[path = "workflow_reload.rs"]
mod workflow_reload;

#[cfg(all(test, unix))]
#[path = "registry/tests.rs"]
mod tests;

impl axum::extract::FromRef<FrontDoorState> for Arc<FamilyContext> {
    fn from_ref(state: &FrontDoorState) -> Self {
        Arc::clone(&state.context)
    }
}

/// The one templates family the daemon registers, capping regexes as the rule engine reads them.
static TEMPLATES: TemplatesFamily = TemplatesFamily::new(cap_patterns);
/// One value for the daemon, because it holds the lock that answers each entry once.
static ATTENTION: MountedAttention<FrontDoorState> =
    MountedAttention::new(|state| state.context.as_ref());
static OBS_FEEDBACK: FeedbackFamily<FrontDoorState> =
    FeedbackFamily::new(|state| state.context.as_ref());
static PIPELINES: workflow_reload::WorkflowReloadFamily = workflow_reload::WorkflowReloadFamily;
static TASKS: gobby_tasks::family::TasksFamily =
    gobby_tasks::family::TasksFamily::production(gobby_tasks::family::TasksActivation::Close);

/// Every route family, one per line, in alphabetical order.
#[rustfmt::skip]
pub static FAMILIES: &[&dyn RouteFamily<FrontDoorState>] = &[
    &AGENTS,
    &AI,
    &AI_EMBEDDING_SWITCH,
    &ATTENTION,
    &AUTH,
    &AdminLifecycleFamily,
    &CHAT,
    &CHECKOUTS,
    &COMMS,
    &CRON,
    &CodeIndexFamily::new(|state: &FrontDoorState| state.context.as_ref()),
    &HealthFamily,
    &HooksFamily::new(|state: &FrontDoorState| state.context.as_ref()),
    &MEMORY,
    &NodeHubFamily,
    &OBS,
    &OBS_FEEDBACK,
    &PIPELINES,
    &PROJECTS,
    &PROVIDERS,
    &RULES,
    &RUNTIME_SIGNED,
    &SESSIONS,
    &SKILLS,
    &SOURCE_CONTROL,
    &StartupProgressFamily,
    &TASKS,
    &TEMPLATES,
    &TerminalFamily,
    &UI,
    &VOICE,
    &WebhooksFamily::new(|state: &FrontDoorState| state.context.as_ref()),
    &crate::mcp::bridge::MCP_BRIDGE,
    &crate::mcp::operations::MCP_OPERATIONS,
    &crate::mcp::registry::management::MCP_REGISTRY,
];

/// The native surfaces the front door claims, in alphabetical order. The routing table
/// appends them, pinned to `Native`, and only their claim rows reach them.
#[cfg(any(unix, windows))]
pub fn surfaces() -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
    vec![
        &LeaseAdminFamily,
        &MachinesFamily,
        &NodeChannelFamily,
        &NodeInternalFamily,
        &RuntimeChallengeFamily,
        &TerminalWriteFamily,
        &WsBridgeFamily,
        &WsNativeFamily,
    ]
}

/// The native surfaces available on targets without the runtime owner.
#[cfg(not(any(unix, windows)))]
pub fn surfaces() -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
    vec![
        &MachinesFamily,
        &NodeChannelFamily,
        &NodeInternalFamily,
        &RuntimeChallengeFamily,
        &WsBridgeFamily,
        &WsNativeFamily,
    ]
}

/// The families the front door may route to, for a pool and a home directory: the
/// registry, plus the runtime family when a pool exists. Families run in `start_rank`
/// order, with registry order inside each rank.
///
/// The runtime family is leaked so it lives as long as the routes, so the serve path calls
/// this once per process and shares the one list.
pub fn selectable(
    pool: Option<&Arc<Pool>>,
    home: &Path,
) -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
    let mut families = FAMILIES.to_vec();
    #[cfg(all(test, unix))]
    if std::env::var_os(tests::CHILD).is_some() {
        families.push(&tests::WorkerOpsProbe);
    }
    if let Some(pool) = pool {
        let runtime: &'static RuntimeFamily = Box::leak(Box::new(RuntimeFamily::new(
            Arc::clone(pool),
            home.to_owned(),
        )));
        families.push(runtime);
    }
    families.sort_by_key(|family| family.start_rank());
    families
}

/// The backend `family` runs on: its explicit route, else its own default.
pub fn selected_backend(
    family: &dyn RouteFamily<FrontDoorState>,
    routes: &BTreeMap<String, RouteBackend>,
) -> RouteBackend {
    routes
        .get(family.name())
        .copied()
        .unwrap_or_else(|| family.default_backend())
}

/// The activation entries of `families`: each family with the backend its route resolves
/// to, as the routing table resolves it. Surfaces are not families and are not activated.
pub fn activation_plan(
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
) -> Vec<ActivationEntry<FrontDoorState>> {
    families
        .iter()
        .map(|&family| ActivationEntry {
            family,
            backend: selected_backend(family, routes),
        })
        .collect()
}
