use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::hook_rows::{HookContextUsage, HookMutationScope};
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};
use serde_json::Value;
use uuid::Uuid;

use super::unavailable;

/// Authenticated scope and owners for one admitted delivery.
pub struct CompactionPorts<'a> {
    pub bound: Option<&'a BoundSession>,
    pub scope: HookMutationScope,
    pub shutting_down: bool,
    pub now: DateTime<Utc>,
    pub attention: Option<&'a dyn CompactionAttention>,
    pub sessions: Option<&'a dyn CompactionSessions>,
    pub terminal: Option<&'a dyn CompactionTerminal>,
    pub summaries: Option<&'a dyn CompactionSummaries>,
}

#[derive(Clone, Copy)]
pub struct CompactionTarget {
    pub id: Uuid,
    pub scope: HookMutationScope,
}

/// The session owner's persisted values for a scoped PostCompact lookup.
#[derive(Clone)]
pub struct CompactionSession {
    pub id: Uuid,
    pub machine_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub source: String,
    pub external_id: String,
    pub model: Option<String>,
    pub context_window: Option<i32>,
    pub terminal_context: Option<Value>,
}

pub type CompactionEffect<'a, T = ()> = BoxFut<'a, Result<T, HandlerError>>;

pub trait CompactionAttention: Sync {
    fn publish<'a>(
        &'a self,
        target: CompactionTarget,
        bound: &'a BoundSession,
    ) -> CompactionEffect<'a>;
}

/// Each operation uses the supplied machine and project when accessing the row.
pub trait CompactionSessions: Sync {
    fn load(&self, target: CompactionTarget) -> CompactionEffect<'_, Option<CompactionSession>>;
    fn set_awaiting_handoff(&self, target: CompactionTarget) -> CompactionEffect<'_, bool>;
    fn reset_context_usage<'a>(
        &'a self,
        target: CompactionTarget,
        usage: HookContextUsage<'a>,
    ) -> CompactionEffect<'a, bool>;
    fn prepare_context_loss(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn reset_agent_context(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn clear_queued_context(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn restore_task_context(&self, target: CompactionTarget) -> CompactionEffect<'_>;
}

pub trait CompactionTerminal: Sync {
    fn record_submit(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn watch_codex_compact(&self, target: CompactionTarget) -> CompactionEffect<'_>;
    fn notify_compact_boundary<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a>;
    fn continue_handoff<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a>;
}

pub trait CompactionSummaries: Sync {
    fn schedule<'a>(
        &'a self,
        target: CompactionTarget,
        event: &'a HookEvent,
    ) -> CompactionEffect<'a>;
}

pub async fn pre_compact(
    _event: &mut HookEvent,
    _ports: &CompactionPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PreCompact))
}

pub async fn post_compact(
    _event: &mut HookEvent,
    _ports: &CompactionPorts<'_>,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::PostCompact))
}

#[cfg(test)]
#[path = "compaction/tests.rs"]
mod tests;
