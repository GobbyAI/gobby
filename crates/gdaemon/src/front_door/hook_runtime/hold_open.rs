//! Synchronous browser interaction after an admitted hook's adapter and rule pass.

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

/// Normalized provider hook kinds that can use the hold-open gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    BeforeTool,
    Permission,
    AfterTool,
    AskUser,
}

/// The session row already proven by ingress, with its persisted session type.
#[derive(Clone, Copy, Debug)]
pub struct Session {
    pub id: Uuid,
    pub web_chat: bool,
}

pub struct Delivery<'a> {
    pub scope: EpochScope,
    pub session: Option<Session>,
    pub hook: Hook,
    pub source: &'a str,
    pub input: &'a Value,
    pub adapter_denied: bool,
}

/// One interaction to create and resolve. For a tool, publish the pending status
/// before waiting. Service failures propagate to the caller.
pub enum Interaction<'a> {
    Tool {
        name: &'a str,
        arguments: &'a Map<String, Value>,
    },
    Question {
        question: &'a Value,
    },
}

/// Side effects owned by the approval, browser interaction and communications services.
pub trait Host: Sync {
    fn auto_approve<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<bool>>;

    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>>;

    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
    ) -> BoxFut<'a, anyhow::Result<Value>>;

    fn remember_approval<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<()>>;

    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>>;
}

/// Return an optional override of the adapter result. The caller must fail the
/// hold decision closed on an error. A denied adapter result remains final.
pub async fn apply(_host: &dyn Host, _delivery: Delivery<'_>) -> anyhow::Result<Option<Value>> {
    Ok(None)
}

#[cfg(test)]
mod tests;
