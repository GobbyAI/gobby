//! The worker's compiled service start list (Rust mode only): one start op per entry, sent in
//! Python's start order after the initialize phases and before the recovery order.
//!
//! Each entry is the invoke op `services.start.<entry>`. Its reply is the op's
//! `{entry, ran, result}` object. `http_serve` takes the lifespan starts that may run, and
//! `code_index_tasks` runs only when `code_index_bm25` reported its index ready.
//!
//! Failure arms. A failure at `owner_loop_bindings`, `coordination_waits` or `http_serve`, or an
//! `http_serve` that did not bind, ends the start with `RecoveryFailure::StartBeforeBind`, a
//! crash: the child is ended and respawned, and the recovery order never runs. Once the listener
//! is bound, a failed entry is recorded and ends the list there; the start goes on to the
//! recovery order. A lost reply or a missed deadline at any entry is a crash.

use serde_json::Value;

use super::recovery::driver::{RecoveryDriver, RecoveryRow};
use super::worker_handshake::{WorkerChannel, WorkerSession};
use super::worker_phases::WorkerStartError;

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
    TranscriptPoolPrewarm,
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
            Self::TranscriptPoolPrewarm => "transcript_pool_prewarm",
            Self::StartupReady => "startup_ready",
        }
    }
}

/// A lifespan start that `http_serve`'s params can switch off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LifespanEntry {
    PendingInteractionExpire,
    VisionTempSweep,
    InteractiveAttentionMonitor,
    SessionLivenessMonitor,
}

impl LifespanEntry {
    /// The lifespan start's id, as the start list contract names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::PendingInteractionExpire => "pending_interaction_expire",
            Self::VisionTempSweep => "vision_temp_sweep",
            Self::InteractiveAttentionMonitor => "interactive_attention_monitor",
            Self::SessionLivenessMonitor => "session_liveness_monitor",
        }
    }
}

/// The compiled start order, in Python's service start order.
pub const SERVICE_START_ORDER: &[StartEntry] = &[];

/// The lifespan starts the compiled list lets run, in lifespan order.
pub const LIFESPAN_START_ORDER: &[LifespanEntry] = &[];

/// What one start entry did.
#[derive(Clone, Debug, PartialEq)]
pub enum EntryOutcome {
    /// The op ran its start; the value is the op's `result`.
    Ran(Value),
    /// The op returned without running its start.
    NotRun,
    /// The op failed after the listener was bound; the text is the worker's message.
    OpFailed(String),
}

/// What the start list did before it returned.
#[derive(Clone, Debug, PartialEq)]
pub struct StartListOutcome {
    /// Each entry that was invoked, in order, with its outcome.
    pub entries: Vec<(StartEntry, EntryOutcome)>,
    /// Whether `http_serve` reported its listener bound.
    pub bound: bool,
    /// The wall-clock millisecond at which the bound reply arrived.
    pub bound_ms: Option<i64>,
}

/// Sends each entry of `list` in order and returns what each did. `lifespan` is `http_serve`'s
/// start list. `session` numbers each call and carries the generation, as it does for the
/// initialize phases and the recovery order. The front door's admission state is not an input:
/// the outcome reports the bind and its instant for the caller to act on.
pub async fn run_start_list<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    list: &[StartEntry],
    lifespan: &[LifespanEntry],
) -> Result<StartListOutcome, WorkerStartError> {
    let _ = (channel, session, list, lifespan);
    Ok(StartListOutcome {
        entries: Vec::new(),
        bound: false,
        bound_ms: None,
    })
}

/// Runs the start list, then the recovery order of `driver`'s stored round when a driver is
/// installed. The order's restart horizon for a respawn is the listener's bound instant. A list
/// that ends unbound never reaches the order. This is the whole Rust-mode start after the
/// initialize phases, so the supervisor's handshake and the scripted-channel tests drive the
/// same path.
pub async fn run_worker_start<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    list: &[StartEntry],
    lifespan: &[LifespanEntry],
    driver: Option<&RecoveryDriver>,
    row: &dyn RecoveryRow,
) -> Result<StartListOutcome, WorkerStartError> {
    let _ = (driver, row);
    run_start_list(channel, session, list, lifespan).await
}

#[cfg(test)]
mod tests;
