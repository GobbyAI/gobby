//! The one ordered place native tool families join the production gateway registry.
//!
//! `production_families` is the composer. Its `Vec` position is the contract: within a
//! server, `ToolRegistry::new` lists a family's tools after every earlier family's
//! tools, so discovery order is exactly this order. A chunk that contributes native tools
//! adds one line here, at the position its plan names, in its own commit. No second
//! composer exists. Rename or reorder a line only together with its owner.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};

use gobby_agents::effects::CreateEffects;
use gobby_ai::AiState;
use gobby_ai::providers::usage::UsageService;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::{RegistryError, ToolFamily, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::composer::ComposerReleasePort;
#[cfg(unix)]
use gobby_source::merge::{MergeFamily, MergeResolver};
use gobby_tasks::mcp::{Fragment, HUB_DESCRIPTION, Slot, compose, read_fragments, write_fragments};
use gobby_workflows::condition::rule_queries::QueryFuture;
use gobby_workflows::engine::hub_enforcement::ToolRegistrations;
use gobby_workflows::engine::tool_class::ToolClassPolicy;

use crate::agent_tools::coordination_wait;
use crate::checkout_create_effects::CheckoutCreateEffects;
use crate::front_door::hook_runtime::policy::RegisteredTools;
use crate::front_door::sessions;
#[cfg(unix)]
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::intercept::NativeTools;

#[path = "registry_hook/agent_inventory.rs"]
mod agent_inventory;
#[path = "registry_hook/pipeline_executions.rs"]
pub(crate) mod pipeline_executions;

use agent_inventory::EvaluationInventory;

/// The gateway's `NativeTools`, for a family composed before serve builds them.
///
/// `production_registry` puts one empty slot in `ServeDeps::services` before any family
/// composes, so a family's routes and hooks read it with
/// `FamilyContext::extension::<NativeToolsSlot>()`. Serve fills it once, before admission,
/// from the `NativeTools` it inserts in the same bag (`fill_native_tools`). The slot holds
/// them weakly, because `NativeTools` owns the registry that owns the families: `get` is
/// `None` before the fill and after serve drops them, and a caller maps `None` to its own
/// typed refusal.
#[derive(Clone, Default)]
pub struct NativeToolsSlot(Arc<OnceLock<Weak<NativeTools>>>);

impl NativeToolsSlot {
    /// Read the gateway's operator tool classification for a hook pass.
    pub fn tool_class_policy(&self) -> ToolClassPolicy {
        let Some(tools) = self.get() else {
            return ToolClassPolicy::default();
        };
        let registry = tools.registry();
        ToolClassPolicy::new(
            registry
                .servers()
                .flat_map(|(server, _)| registry.tools(server))
                .filter(|tool| tool.terminal_control())
                .map(|tool| tool.name()),
        )
    }

    /// The filled tools, while serve still holds them.
    pub fn get(&self) -> Option<Arc<NativeTools>> {
        self.0.get()?.upgrade()
    }

    /// Points the slot at `tools`. The first fill stays; a later one changes nothing.
    pub fn fill(&self, tools: &Arc<NativeTools>) {
        // A second fill is refused by design, so its returned value carries nothing.
        let _ = self.0.set(Arc::downgrade(tools));
    }
}

impl ToolRegistrations for NativeToolsSlot {
    fn is_read_only<'a>(&'a self, server: &'a str, tool: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async move {
            Ok(self.get().is_some_and(|tools| {
                tools
                    .registry()
                    .tool(server, tool)
                    .is_some_and(|registration| {
                        registration.read_only() && registration.nested_callable()
                    })
            }))
        })
    }
}

/// The rule pass reads both classes from the slot on each pass, because serve fills it after the
/// pass is built. Before the fill and after serve drops the tools, no tool is an operator tool:
/// a terminal-control tool then gets no exemption from a step's MCP list, which fails closed.
impl RegisteredTools for NativeToolsSlot {
    fn tool_classes(&self) -> ToolClassPolicy {
        self.tool_class_policy()
    }
}

/// Fills the bag's `NativeToolsSlot` from the bag's `NativeTools`, so the slot reaches the
/// very instance every route reads. Serve calls it on the start context, before admission.
pub fn fill_native_tools(ctx: &FamilyContext) {
    gobby_voice::bind_vocabulary_config(ctx);
    super::in_process::config::bind_config_tools(ctx);
    if let (Some(slot), Some(tools)) = (
        ctx.extension::<NativeToolsSlot>(),
        ctx.extension::<NativeTools>(),
    ) {
        slot.fill(&tools);
    }
}

/// Shared by the tool handlers and family startup, which installs AI after registry composition.
#[derive(Default)]
struct ToolAiServices {
    decisions: super::in_process::decisions::AiSlot,
    capacity: Arc<OnceLock<Arc<UsageService>>>,
    #[cfg(unix)]
    resolver: Arc<OnceLock<Arc<dyn MergeResolver>>>,
}

impl ToolAiServices {
    fn bind(&self, state: &Arc<AiState>) {
        let _ = self.decisions.set(Arc::clone(state));
        if let Some(usage) = state.provider_usage() {
            let _ = self.capacity.set(usage);
        }
        #[cfg(unix)]
        self.resolver.get_or_init(|| {
            Arc::new(MergeModel(gobby_ai::llm::TextGenerationService::new(
                Arc::clone(state),
            )))
        });
    }
}

/// Make the installed AI services visible to native tool handlers before admission.
pub(crate) fn bind_tool_ai(ctx: &FamilyContext) {
    if let (Some(services), Some(state)) = (
        ctx.extension::<ToolAiServices>(),
        ctx.extension::<Arc<AiState>>(),
    ) {
        services.bind(state.as_ref());
    }
}

/// The daemon's resolved Gobby home, for the templates tool family, whose calls export under
/// it, and the machine ID tool, which reads it. Serve inserts it in `ServeDeps::services`
/// before composing. The composer leaves both out while the bag holds none; it never supplies
/// a home of its own.
#[derive(Clone, Debug)]
pub struct TemplatesHome(pub PathBuf);

/// The process-owned Memory family shared with HTTP and lifecycle hooks.
pub(crate) struct ServeMemory(pub &'static gobby_memory::MemoryFamily);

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
    /// The terminal owner shared with the Sessions HTTP routes.
    pub composer_release: Option<ComposerReleasePort>,
    #[cfg(unix)]
    pub worker_ops: WorkerOps,
}

/// The native tool families of the production gateway, in listing order.
pub fn production_families(deps: &mut ServeDeps<'_>) -> Vec<Box<dyn ToolFamily>> {
    production_families_with_broker(deps, None, Vec::new(), Vec::new())
}

fn production_families_with_broker(
    deps: &mut ServeDeps<'_>,
    broker: Option<crate::websocket::broker::BroadcastBroker>,
    task_writes: Vec<Fragment>,
    close_and_landing: Vec<Fragment>,
) -> Vec<Box<dyn ToolFamily>> {
    // Python registers each write before the reads of its slot (create_task before
    // get_task, add_dependency before get_dependency_tree).
    let mut fragments = if task_writes.is_empty() {
        write_fragments(Arc::clone(&deps.pool))
    } else {
        task_writes
    };
    fragments.extend(read_fragments(Arc::clone(&deps.pool)));
    fragments.extend(close_and_landing);
    if let Some(home) = deps.services.get::<TemplatesHome>() {
        fragments.push(Fragment {
            slot: Slot::HubIdentity,
            family: Box::new(super::in_process::machine::MachineIdTool(home.0.clone())),
        });
    }
    fragments.push(Fragment {
        slot: Slot::HubProjects,
        family: Box::new(gobby_projects::projects::hub_tools(
            Arc::clone(&deps.pool),
            HUB_DESCRIPTION,
        )),
    });
    fragments.push(Fragment {
        slot: Slot::HubCrossProjectSessions,
        family: Box::new(sessions::hub_tools(&deps.pool)),
    });
    fragments.push(Fragment {
        slot: Slot::HubStats,
        family: gobby_obs::hub_stats::family(Arc::clone(&deps.pool), HUB_DESCRIPTION),
    });
    let mut families = compose(fragments);
    families.push(Box::new(
        super::registry::management::tools::ManagementTools(
            super::registry::management::Service::for_tools(Arc::clone(&deps.pool), deps.services),
        ),
    ));
    if let Some(backend) = deps.services.get::<super::external::ExternalBackend>() {
        families.push(Box::new(super::resource::ResourceTools(backend)));
    }
    let processor = Arc::new(sessions::TranscriptProcessorSlot::default());
    let mut tools =
        sessions::tools(&deps.pool).with_transcript_flusher(processor.status_line_flusher());
    if let Some(host) = deps
        .services
        .get::<gobby_sessions::transcript_service::TranscriptHost>()
    {
        tools = tools.with_transcripts(host);
    }
    deps.services.insert_shared(processor);
    if let Some(port) = deps.composer_release.clone() {
        tools = tools.with_composer_release(port);
    }
    // One terminal owner serves the Sessions routes through the extensions.
    #[cfg(unix)]
    {
        let owner = terminal_owner(deps, broker.as_ref());
        deps.services
            .insert(gobby_sessions::ports::SessionTerminalsPort(Arc::new(owner)));
    }
    families.push(Box::new(tools));
    // Serve binds the terminal tools' transcripts once its family context exists.
    #[cfg(unix)]
    {
        let transcripts = crate::terminal_tools::TerminalTranscripts::default();
        deps.services.insert(transcripts.clone());
        families.push(crate::terminal_tools::family(
            Arc::clone(&deps.pool),
            deps.worker_ops.clone(),
            transcripts,
            deps.services
                .get::<crate::terminal_tools::target_gate::NativeTargetGate>(),
        ));
    }
    families.push(gobby_voice::vocabulary_tools(
        Arc::clone(&deps.pool),
        deps.services,
    ));
    let inventory = deps
        .services
        .get::<EvaluationInventory>()
        .map(|reader| -> Arc<dyn gobby_workflows::registry::AgentMcpInventoryReader> { reader });
    families.push(gobby_workflows::registry::contribute_with_agent_inventory(
        Arc::clone(&deps.pool),
        deps.services,
        inventory,
    ));
    families.extend(pipeline_executions::families(deps));
    if let Some(home) = deps.services.get::<TemplatesHome>() {
        families.push(gobby_templates::mcp::family(
            Arc::clone(&deps.pool),
            gobby_workflows::condition::regex_specs::cap_patterns,
            home.0.clone(),
        ));
    }
    if let Some(reload) = deps
        .services
        .get::<crate::serve::native_reload::WorkflowReload>()
    {
        families.push(Box::new((*reload).clone()));
    }
    families.push(gobby_workflows::registry::contribute_session_tools(
        Arc::clone(&deps.pool),
        sessions::definition_capabilities(Arc::clone(&deps.pool)),
    ));
    let capabilities = crate::agent_tools::PreviewCapabilities::default();
    capabilities.bind(deps.services.get());
    deps.services.insert(capabilities.clone());
    families.push(crate::agent_tools::family(
        Arc::clone(&deps.pool),
        broker,
        deps.services.get::<gobby_terminals::WorkspaceRead>(),
        deps.services,
        deps.services.get::<crate::agent_spawn::SpawnSlot>(),
        capabilities,
        #[cfg(unix)]
        deps.worker_ops.clone(),
    ));
    families.extend(checkout_families(deps));
    if coordination_wait::NATIVE_CUT {
        families.push(coordination_wait::candidate_family(Arc::clone(&deps.pool)));
    }
    families.push(Box::new(gobby_comms::mcp::CommsTools::new(Arc::clone(
        &deps.pool,
    ))));
    families.push(super::in_process::config::config_tools(
        Arc::clone(&deps.pool),
        deps.services,
    ));
    if let Some(cron) = deps.services.get::<super::in_process::cron::CronTools>() {
        families.push(Box::new(*cron));
    }
    families.push(Box::new(super::results::ResultsTools(Arc::clone(
        &deps.pool,
    ))));
    let ai_services = ToolAiServices::default();
    #[cfg(unix)]
    if let Some(resolver) = deps.services.get::<Arc<dyn MergeResolver>>() {
        let _ = ai_services.resolver.set(Arc::clone(resolver.as_ref()));
    }
    if let Some(state) = deps.services.get::<Arc<AiState>>() {
        ai_services.bind(state.as_ref());
    }
    families.push(gobby_obs::metrics_tools::family_with_capacity_slot(
        Arc::clone(&deps.pool),
        Arc::clone(&ai_services.capacity),
    ));
    families.push(Box::new(super::in_process::DecisionsFamily::with_slot(
        Arc::clone(&ai_services.decisions),
    )));
    if let Some(ops) = deps.services.get::<gobby_terminals::WorkspaceOps>() {
        families.push(Box::new(gobby_terminals::WorkspaceMcp::new(Some(ops))));
    }
    #[cfg(unix)]
    families.push(merge_family(deps, Arc::clone(&ai_services.resolver)));
    #[cfg(unix)]
    deps.services.insert(Arc::clone(&ai_services.resolver));
    deps.services.insert(ai_services);
    let memory = deps
        .services
        .get::<ServeMemory>()
        .map_or(&gobby_memory::MEMORY, |binding| binding.0);
    families.push(Box::new(
        super::in_process::review_learning::ReviewLearningFamily::new(memory),
    ));
    families.push(Box::new(super::in_process::memory::MemoryToolsFamily::new(
        memory,
    )));
    #[cfg(unix)]
    families.push(Box::new(crate::plans_registry::PlansTools(
        Arc::clone(&deps.pool),
        crate::family_start::install_config_channel(deps.services),
    )));
    families.push(Box::new(crate::feedback_tools::FeedbackTools::new(
        gobby_obs::feedback::FeedbackReviewService::new(Arc::clone(&deps.pool), Default::default()),
    )));
    families
}

/// The gobby-worktrees and gobby-clones families over the served pool, home and effects, and
/// nothing when the bag holds no home. The checkout routes read the create effects from the
/// same bag. The families keep a copy of the bag taken before the registry exists, so nothing
/// in it can own them back.
fn checkout_families(deps: &mut ServeDeps<'_>) -> Vec<Box<dyn ToolFamily>> {
    let Some(home) = deps.services.get::<TemplatesHome>() else {
        return Vec::new();
    };
    let home = home.0.clone();
    if deps.services.get::<Arc<dyn CreateEffects>>().is_none() {
        let effects: Arc<dyn CreateEffects> = Arc::new(CheckoutCreateEffects::new(
            home.clone(),
            Arc::clone(&deps.pool),
        ));
        deps.services.insert(effects);
    }
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    gobby_agents::checkout_tools::families(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&deps.pool)),
        config,
        home,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: deps.services.clone(),
    }))
}

#[cfg(unix)]
fn merge_family(
    deps: &ServeDeps<'_>,
    resolver: Arc<OnceLock<Arc<dyn MergeResolver>>>,
) -> Box<dyn ToolFamily> {
    let machine = deps
        .services
        .get::<TemplatesHome>()
        .and_then(|home| gobby_core::machine::read_machine_id_from_home(&home.0).ok())
        .and_then(|id| id.parse().ok());
    Box::new(MergeFamily::with_resolver_slot(
        Arc::clone(&deps.pool),
        machine,
        resolver,
    ))
}

#[cfg(unix)]
struct MergeModel(gobby_ai::llm::TextGenerationService);

#[cfg(unix)]
impl MergeResolver for MergeModel {
    fn resolve(&self, prompt: String) -> gobby_core::route_family::BoxFut<'_, Option<String>> {
        Box::pin(async move {
            self.0
                .generate_feature_result(
                    "merge_resolution",
                    gobby_ai::llm::TextGenerationRequest {
                        prompt,
                        caller: Some("merge_resolve".into()),
                        total_timeout_seconds: Some(90.0),
                        ..Default::default()
                    },
                )
                .await
                .ok()
                .map(|result| result.text)
        })
    }
}

/// The Sessions terminal owner over the served home, announcing through the served terminal
/// handle and `broker` when both exist, and cleared labels through the served workspace
/// reader, which exists only when both workspace routes are Native.
#[cfg(unix)]
fn terminal_owner(
    deps: &ServeDeps<'_>,
    broker: Option<&crate::websocket::broker::BroadcastBroker>,
) -> crate::session_terminals::SessionTerminals {
    use crate::session_terminals::SessionTerminals;
    use crate::websocket::broker::BroadcastBrokerPublisher;
    let pool = Arc::clone(&deps.pool);
    let owner = match deps.services.get::<TemplatesHome>() {
        Some(home) => SessionTerminals::for_home(pool, &home.0),
        None => SessionTerminals::new(pool),
    };
    let owner = match deps.services.get::<gobby_terminals::WorkspaceRead>() {
        Some(workspaces) => owner.announcing_labels(workspaces),
        None => owner,
    };
    match (
        deps.services.get::<gobby_terminals::ws::TerminalHandle>(),
        broker,
    ) {
        (Some(handle), Some(broker)) => owner.announcing(
            handle,
            Arc::new(BroadcastBrokerPublisher::new(broker.clone())),
        ),
        _ => owner,
    }
}

/// The production registry: an empty `NativeToolsSlot` in the bag, then
/// `production_families` compiled by `ToolRegistry::new`.
pub fn production_registry(deps: &mut ServeDeps<'_>) -> Result<ToolRegistry, RegistryError> {
    compile_registry(deps, None, Vec::new(), Vec::new())
}

pub(crate) fn registry_with_broker(
    deps: &mut ServeDeps<'_>,
    broker: crate::websocket::broker::BroadcastBroker,
    task_writes: Vec<Fragment>,
    close_and_landing: Vec<Fragment>,
) -> Result<ToolRegistry, RegistryError> {
    compile_registry(deps, Some(broker), task_writes, close_and_landing)
}

fn compile_registry(
    deps: &mut ServeDeps<'_>,
    broker: Option<crate::websocket::broker::BroadcastBroker>,
    task_writes: Vec<Fragment>,
    close_and_landing: Vec<Fragment>,
) -> Result<ToolRegistry, RegistryError> {
    deps.services.insert(NativeToolsSlot::default());
    let inventory = deps
        .services
        .get::<super::external::ExternalBackend>()
        .map(|backend| {
            let inventory = Arc::new(EvaluationInventory::new(Arc::clone(&deps.pool), backend));
            deps.services.insert_shared(Arc::clone(&inventory));
            inventory
        });
    let registry = ToolRegistry::new(production_families_with_broker(
        deps,
        broker,
        task_writes,
        close_and_landing,
    ))?;
    if let Some(inventory) = inventory {
        inventory.bind_internal(&registry);
    }
    Ok(registry)
}

#[cfg(all(test, unix))]
#[path = "registry_hook/tests.rs"]
mod tests;
