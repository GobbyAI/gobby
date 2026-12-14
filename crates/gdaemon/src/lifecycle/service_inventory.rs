//! Platform-neutral worker service and lifespan order.

/// One entry of the worker start list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StartEntry {
    MessageProcessor,
    OwnerLoopBindings,
    CoordinationWaits,
    HttpServe,
    WebChatRuntime,
    GenerationEndpointHealth,
    TerminalHost,
    WebsocketServer,
    McpConnections,
    CodeIndexBm25,
    EmbeddingCheck,
    ExpansionCleanup,
    VectorStore,
    CodeIndexTasks,
    UiDevelopmentServer,
    StartupReady,
}

impl StartEntry {
    /// The entry's id, as the start list contract and its worker op name it.
    pub fn name(self) -> &'static str {
        match self {
            Self::MessageProcessor => "message_processor",
            Self::OwnerLoopBindings => "owner_loop_bindings",
            Self::CoordinationWaits => "coordination_waits",
            Self::HttpServe => "http_serve",
            Self::WebChatRuntime => "web_chat_runtime",
            Self::GenerationEndpointHealth => "generation_endpoint_health",
            Self::TerminalHost => "terminal_host",
            Self::WebsocketServer => "websocket_server",
            Self::McpConnections => "mcp_connections",
            Self::CodeIndexBm25 => "code_index_bm25",
            Self::EmbeddingCheck => "embedding_check",
            Self::ExpansionCleanup => "expansion_cleanup",
            Self::VectorStore => "vector_store",
            Self::CodeIndexTasks => "code_index_tasks",
            Self::UiDevelopmentServer => "ui_development_server",
            Self::StartupReady => "startup_ready",
        }
    }
}

/// A lifespan start that `http_serve`'s params can switch off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LifespanEntry {
    PendingInteractionExpire,
    InteractiveAttentionMonitor,
    SessionLivenessMonitor,
}

impl LifespanEntry {
    /// The lifespan start's id, as the start list contract names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::PendingInteractionExpire => "pending_interaction_expire",
            Self::InteractiveAttentionMonitor => "interactive_attention_monitor",
            Self::SessionLivenessMonitor => "session_liveness_monitor",
        }
    }
}

/// The compiled start order, in Python's service start order.
pub const SERVICE_START_ORDER: &[StartEntry] = &[
    StartEntry::MessageProcessor,
    StartEntry::OwnerLoopBindings,
    StartEntry::CoordinationWaits,
    StartEntry::HttpServe,
    StartEntry::WebChatRuntime,
    StartEntry::GenerationEndpointHealth,
    StartEntry::TerminalHost,
    StartEntry::WebsocketServer,
    StartEntry::McpConnections,
    StartEntry::CodeIndexBm25,
    StartEntry::EmbeddingCheck,
    StartEntry::ExpansionCleanup,
    StartEntry::VectorStore,
    StartEntry::CodeIndexTasks,
    StartEntry::UiDevelopmentServer,
    StartEntry::StartupReady,
];

/// The lifespan starts the compiled list lets run, in lifespan order.
pub const LIFESPAN_START_ORDER: &[LifespanEntry] = &[
    LifespanEntry::PendingInteractionExpire,
    LifespanEntry::InteractiveAttentionMonitor,
    LifespanEntry::SessionLivenessMonitor,
];
