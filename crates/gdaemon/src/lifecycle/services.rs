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
//!
//! A reply may carry an optional `errors` member naming the subsystems whose tracked start
//! failed. Only ids in [`REPORTED_SUBSYSTEMS`] reach the startup row, each once, with the row's
//! fixed reason; the worker's text stays in its log. Anything else in the member is ignored.

use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};

use super::recovery::driver::{OrderReport, RecoveryDriver, RecoveryRow};
use super::worker_handshake::{
    ProtocolViolation, WorkerCallError, WorkerChannel, WorkerSession, perform_invoke,
};
use super::worker_phases::{RecoveryFailure, WorkerStartError};

/// The step every start list failure names.
const STEP: &str = "start_list";
/// The prefix of every start entry's op name.
const OP_PREFIX: &str = "services.start.";

/// The subsystem ids a start reply's `errors` member may name: the tracked starts whose
/// failure Python mode recorded before its reply. Each is a public step name.
pub(crate) const REPORTED_SUBSYSTEMS: &[&str] = &[
    "mcp_servers",
    "embeddings",
    "terminal_host",
    "code_index_bm25",
    "code_index_tasks",
    "ui_development_server",
    "communications",
];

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
    /// The recovery order's result, when a driver ran the order.
    pub order: Option<OrderReport>,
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
    run_start_list_with_bind(channel, session, list, lifespan, None, &NoRow, &|| {}).await
}

/// The row of a start list run without a startup row: it records nothing.
struct NoRow;

impl RecoveryRow for NoRow {
    fn pending(&self) {}
    fn ready(&self) {}
    fn record(&self, _name: &'static str, _outcome: StepOutcome) {}
}

/// `on_bound` runs once the listener reports bound, before `driver` opens admission. `row`
/// takes each reported subsystem failure.
async fn run_start_list_with_bind<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    list: &[StartEntry],
    lifespan: &[LifespanEntry],
    driver: Option<&RecoveryDriver>,
    row: &dyn RecoveryRow,
    on_bound: &(dyn Fn() + Sync),
) -> Result<StartListOutcome, WorkerStartError> {
    let mut outcome = StartListOutcome {
        entries: Vec::new(),
        bound: false,
        bound_ms: None,
        order: None,
    };
    let mut bm25_ready = false;
    for &entry in list {
        if entry == StartEntry::CodeIndexTasks && !bm25_ready {
            continue;
        }
        let op = format!("{OP_PREFIX}{}", entry.name());
        let mut value = match perform_invoke(channel, session, &op, params(entry, lifespan)).await {
            Ok(value) => value,
            Err(error) => {
                // The worker answered: the entry failed. Any other call error is a crash.
                let message = match &error {
                    WorkerCallError::OpFailed(body) | WorkerCallError::Refused(body) => {
                        body.message.clone()
                    }
                    _ => return Err(call_failed(error)),
                };
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "worker start entry {} failed: {message}",
                    entry.name()
                );
                if !outcome.bound {
                    return Err(before_bind(entry));
                }
                outcome
                    .entries
                    .push((entry, EntryOutcome::OpFailed(message)));
                return Ok(outcome);
            }
        };
        let (ran, result) = decode_reply(entry, &mut value)
            .map_err(|violation| call_failed(WorkerCallError::Protocol(violation)))?;
        record_reported_errors(&value, row);
        match entry {
            StartEntry::HttpServe if !(ran && result["bound"] == Value::Bool(true)) => {
                return Err(before_bind(entry));
            }
            StartEntry::HttpServe => {
                outcome.bound = true;
                outcome.bound_ms = Some(now_ms());
                on_bound();
                if let Some(driver) = driver {
                    driver.listener_bound();
                }
            }
            StartEntry::CodeIndexBm25 => bm25_ready = ran && result == Value::Bool(true),
            _ => {}
        }
        let entry_outcome = if ran {
            EntryOutcome::Ran(result)
        } else {
            EntryOutcome::NotRun
        };
        outcome.entries.push((entry, entry_outcome));
    }
    Ok(outcome)
}

/// The params of `entry`'s op: the lifespan list for `http_serve`, the index's readiness for
/// `code_index_tasks` (sent only when ready), and none for any other entry.
fn params(entry: StartEntry, lifespan: &[LifespanEntry]) -> Value {
    match entry {
        StartEntry::HttpServe => {
            let names: Vec<&str> = lifespan.iter().map(|start| start.name()).collect();
            json!({ "lifespan": names })
        }
        StartEntry::CodeIndexTasks => json!({ "bm25_ready": true }),
        _ => json!({}),
    }
}

/// Decodes a start op's `{entry, ran, result}` reply into `ran` and `result`. The reply must
/// name `entry`; a missing `result` is null, and any other member is left in place.
fn decode_reply(entry: StartEntry, value: &mut Value) -> Result<(bool, Value), ProtocolViolation> {
    let Value::Object(fields) = value else {
        return Err(ProtocolViolation::Malformed);
    };
    if fields.get("entry").and_then(Value::as_str) != Some(entry.name()) {
        return Err(ProtocolViolation::Malformed);
    }
    let ran = fields
        .get("ran")
        .and_then(Value::as_bool)
        .ok_or(ProtocolViolation::Malformed)?;
    Ok((ran, fields.remove("result").unwrap_or(Value::Null)))
}

/// Records on `row`, as failed, each [`REPORTED_SUBSYSTEMS`] id that `reply`'s `errors` list
/// names, once each. Only the list's first items, as many as the set holds, are read; a
/// missing or non-list member, a non-string item and an undeclared id are ignored.
pub(crate) fn record_reported_errors(reply: &Value, row: &dyn RecoveryRow) {
    let Some(items) = reply.get("errors").and_then(Value::as_array) else {
        return;
    };
    let mut recorded: Vec<&'static str> = Vec::new();
    for item in items.iter().take(REPORTED_SUBSYSTEMS.len()) {
        let declared = item
            .as_str()
            .and_then(|text| REPORTED_SUBSYSTEMS.iter().copied().find(|id| *id == text));
        if let Some(id) = declared
            && !recorded.contains(&id)
        {
            recorded.push(id);
            row.record(id, StepOutcome::Failed);
        }
    }
}

/// A crash-class call error at the start list.
fn call_failed(error: WorkerCallError) -> WorkerStartError {
    WorkerStartError::from_exchange(STEP, error, |error| WorkerStartError::Recovery {
        step: STEP,
        cause: RecoveryFailure::Call(error),
    })
}

/// The start ended before the listener was bound, at `entry`.
fn before_bind(entry: StartEntry) -> WorkerStartError {
    WorkerStartError::Recovery {
        step: STEP,
        cause: RecoveryFailure::StartBeforeBind {
            entry: entry.name(),
        },
    }
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

/// Runs the start list, then the recovery order of `driver`'s stored round when a driver is
/// installed. The order's restart horizon for a respawn is the listener's bound instant. A list
/// that ends unbound never reaches the order. This is the whole Rust-mode start after the
/// initialize phases, so the supervisor's handshake and the scripted-channel tests drive the
/// same path. `on_bound` runs at the listener's bind, before admission opens.
pub async fn run_worker_start<C: WorkerChannel>(
    channel: &mut C,
    session: &mut WorkerSession,
    list: &[StartEntry],
    lifespan: &[LifespanEntry],
    driver: Option<&RecoveryDriver>,
    row: &dyn RecoveryRow,
    on_bound: &(dyn Fn() + Sync),
) -> Result<StartListOutcome, WorkerStartError> {
    let mut outcome =
        run_start_list_with_bind(channel, session, list, lifespan, driver, row, on_bound).await?;
    let Some(bound_ms) = outcome.bound_ms.filter(|_| outcome.bound) else {
        return Err(before_bind(StartEntry::HttpServe));
    };
    if let Some(driver) = driver {
        outcome.order = Some(
            driver
                .run_order(channel, session, driver.round(), bound_ms, row)
                .await?,
        );
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
