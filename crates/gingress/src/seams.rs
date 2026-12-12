//! Typed collaborator identities and operations at the hook manager boundary.

mod handlers;
pub use handlers::{GrokPendingContext, HandlerError, HookHandlers, PendingContextError};

#[cfg(test)]
mod scripted;
#[cfg(test)]
mod tests;

/// Identity of a collaborator in a recorded pipeline delivery.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Collaborator {
    AgentRunManager,
    AttentionMetadataStore,
    Broadcaster,
    /// Injected MCP collaborator retained as an unread corpus control.
    CallTool,
    CodeIndexTrigger,
    GetMachineId,
    MemoryManager,
    MessageProcessorResolver,
    ProgressTracker,
    ResolveProjectId,
    SessionCoordinator,
    SessionEndAutoLinkWorker,
    SessionManager,
    SessionTaskManager,
    SkillManager,
    TaskManager,
    TerminalManager,
    TerminalRuntimeRegistry,
    WebhookDispatcher,
    WorkflowConfigResolver,
    WorkflowHandler,
    WorktreeManager,
}

impl Collaborator {
    pub fn from_recorded_name(name: &str) -> Option<Self> {
        Some(match name {
            "agent_run_manager" => Self::AgentRunManager,
            "attention_metadata_store" => Self::AttentionMetadataStore,
            "broadcaster" => Self::Broadcaster,
            "call_tool" => Self::CallTool,
            "code_index_trigger" => Self::CodeIndexTrigger,
            "get_machine_id" => Self::GetMachineId,
            "memory_manager" => Self::MemoryManager,
            "message_processor_resolver" => Self::MessageProcessorResolver,
            "progress_tracker" => Self::ProgressTracker,
            "resolve_project_id" => Self::ResolveProjectId,
            "session_coordinator" => Self::SessionCoordinator,
            "session_end_auto_link_worker" => Self::SessionEndAutoLinkWorker,
            "session_manager" => Self::SessionManager,
            "session_task_manager" => Self::SessionTaskManager,
            "skill_manager" => Self::SkillManager,
            "task_manager" => Self::TaskManager,
            "terminal_manager" => Self::TerminalManager,
            "terminal_runtime_registry" => Self::TerminalRuntimeRegistry,
            "webhook_dispatcher" => Self::WebhookDispatcher,
            "workflow_config_resolver" => Self::WorkflowConfigResolver,
            "workflow_handler" => Self::WorkflowHandler,
            "worktree_manager" => Self::WorktreeManager,
            _ => return None,
        })
    }
}

/// Operations grouped by the ingress service that owns them.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Operation {
    Sessions(SessionsOperation),
    Tasks(TasksOperation),
    Agents(AgentsOperation),
    Terminals(TerminalsOperation),
    Skills(SkillsOperation),
    Config(ConfigOperation),
    Projects(ProjectsOperation),
    CodeIndex(CodeIndexOperation),
    Broadcast(BroadcastOperation),
    Memory(MemoryOperation),
    Webhooks(WebhooksOperation),
}

impl Operation {
    pub fn from_recorded_call(collaborator: Collaborator, method: &str) -> Option<Self> {
        use Collaborator as C;
        // The manifest's call_tool is unread. It has no recorded operation.
        Some(match (collaborator, method) {
            (C::SessionManager, "_notify_session_change") => {
                Self::Sessions(SessionsOperation::NotifyChange)
            }
            (C::SessionManager, "bind_native_clear_successor") => {
                Self::Sessions(SessionsOperation::BindNativeClearSuccessor)
            }
            (C::SessionManager, "cache_session_mapping") => {
                Self::Sessions(SessionsOperation::CacheMapping)
            }
            (C::SessionManager, "db") => Self::Sessions(SessionsOperation::ReadDatabase),
            (C::SessionManager, "find_by_external_id") => {
                Self::Sessions(SessionsOperation::FindByExternalId)
            }
            (C::SessionManager, "find_by_external_id_any_project") => {
                Self::Sessions(SessionsOperation::FindByExternalIdAnyProject)
            }
            (C::SessionManager, "get") => Self::Sessions(SessionsOperation::Get),
            (C::SessionManager, "rebind_resumed_terminal_session") => {
                Self::Sessions(SessionsOperation::RebindResumedTerminal)
            }
            (C::SessionManager, "register_session") => Self::Sessions(SessionsOperation::Register),
            (C::SessionManager, "update") => Self::Sessions(SessionsOperation::Update),
            (C::SessionManager, "update_context_usage") => {
                Self::Sessions(SessionsOperation::UpdateContextUsage)
            }
            (C::SessionManager, "update_session_status") => {
                Self::Sessions(SessionsOperation::UpdateStatus)
            }
            (C::SessionManager, "update_status_if_non_terminal") => {
                Self::Sessions(SessionsOperation::UpdateStatusIfNonTerminal)
            }
            (C::SessionCoordinator, "_event_loop") => {
                Self::Sessions(SessionsOperation::ReadCoordinatorLoop)
            }
            (C::SessionCoordinator, "register_session") => {
                Self::Sessions(SessionsOperation::RegisterWithCoordinator)
            }
            (C::ProgressTracker, "record_tool_call") => {
                Self::Sessions(SessionsOperation::RecordToolCall)
            }
            (C::ProgressTracker, "record_tool_start") => {
                Self::Sessions(SessionsOperation::RecordToolStart)
            }
            (C::SessionTaskManager, "get_session_tasks") => {
                Self::Tasks(TasksOperation::GetSessionTasks)
            }
            (C::TaskManager, "list_tasks") => Self::Tasks(TasksOperation::List),
            (C::SessionEndAutoLinkWorker, "submit") => {
                Self::Tasks(TasksOperation::SubmitSessionEndAutoLink)
            }
            (C::AgentRunManager, "(attribute read)") => {
                Self::Agents(AgentsOperation::ReadRunManager)
            }
            (C::MessageProcessorResolver, "__call__") => {
                Self::Agents(AgentsOperation::ResolveMessageProcessor)
            }
            (C::TerminalManager, "get_live_for_session") => {
                Self::Terminals(TerminalsOperation::GetLiveForSession)
            }
            (C::TerminalRuntimeRegistry, "(attribute read)") => {
                Self::Terminals(TerminalsOperation::ReadRuntimeRegistry)
            }
            (C::AttentionMetadataStore, "set") => {
                Self::Terminals(TerminalsOperation::SetAttentionMetadata)
            }
            (C::SkillManager, "match_triggers") => Self::Skills(SkillsOperation::MatchTriggers),
            (C::WorkflowHandler, "rule_engine") => Self::Config(ConfigOperation::ReadRuleEngine),
            (C::WorkflowConfigResolver, "__call__") => {
                Self::Config(ConfigOperation::ResolveWorkflowConfig)
            }
            (C::GetMachineId, "__call__") => Self::Projects(ProjectsOperation::GetMachineId),
            (C::ResolveProjectId, "__call__") => {
                Self::Projects(ProjectsOperation::ResolveProjectId)
            }
            (C::WorktreeManager, "db") => Self::Projects(ProjectsOperation::ReadWorktreeDatabase),
            (C::WorktreeManager, "get_by_path") => {
                Self::Projects(ProjectsOperation::GetWorktreeByPath)
            }
            (C::WorktreeManager, "has_path_on_other_machine") => {
                Self::Projects(ProjectsOperation::HasWorktreePathOnOtherMachine)
            }
            (C::CodeIndexTrigger, "notify_file_changed") => {
                Self::CodeIndex(CodeIndexOperation::NotifyFileChanged)
            }
            (C::Broadcaster, "broadcast_event") => {
                Self::Broadcast(BroadcastOperation::BroadcastEvent)
            }
            (C::MemoryManager, "(attribute read)") => Self::Memory(MemoryOperation::ReadManager),
            (C::WebhookDispatcher, "_build_payload") => {
                Self::Webhooks(WebhooksOperation::BuildPayload)
            }
            (C::WebhookDispatcher, "_dispatch_blocking") => {
                Self::Webhooks(WebhooksOperation::DispatchBlocking)
            }
            (C::WebhookDispatcher, "_matches_event") => {
                Self::Webhooks(WebhooksOperation::MatchesEvent)
            }
            (C::WebhookDispatcher, "_new_client") => Self::Webhooks(WebhooksOperation::NewClient),
            (C::WebhookDispatcher, "config") => Self::Webhooks(WebhooksOperation::ReadConfig),
            (C::WebhookDispatcher, "get_blocking_decision") => {
                Self::Webhooks(WebhooksOperation::GetBlockingDecision)
            }
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SessionsOperation {
    NotifyChange,
    BindNativeClearSuccessor,
    CacheMapping,
    ReadDatabase,
    FindByExternalId,
    FindByExternalIdAnyProject,
    Get,
    RebindResumedTerminal,
    Register,
    Update,
    UpdateContextUsage,
    UpdateStatus,
    UpdateStatusIfNonTerminal,
    ReadCoordinatorLoop,
    RegisterWithCoordinator,
    RecordToolCall,
    RecordToolStart,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TasksOperation {
    GetSessionTasks,
    List,
    SubmitSessionEndAutoLink,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AgentsOperation {
    ReadRunManager,
    ResolveMessageProcessor,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TerminalsOperation {
    GetLiveForSession,
    ReadRuntimeRegistry,
    SetAttentionMetadata,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SkillsOperation {
    MatchTriggers,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ConfigOperation {
    ReadRuleEngine,
    ResolveWorkflowConfig,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ProjectsOperation {
    GetMachineId,
    ResolveProjectId,
    ReadWorktreeDatabase,
    GetWorktreeByPath,
    HasWorktreePathOnOtherMachine,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CodeIndexOperation {
    NotifyFileChanged,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BroadcastOperation {
    BroadcastEvent,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MemoryOperation {
    /// The legacy manager availability observation recorded by P0.
    ReadManager,
    SurfaceMemories,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum WebhooksOperation {
    BuildPayload,
    DispatchBlocking,
    MatchesEvent,
    NewClient,
    ReadConfig,
    GetBlockingDecision,
    Trigger,
    Close,
}
