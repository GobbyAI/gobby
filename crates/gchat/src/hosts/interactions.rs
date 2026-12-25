//! Interaction requests scoped to the currently running turn.
use std::time::Duration;

use serde_json::Value;

use super::state::Callbacks;
use crate::turn_hooks::ToolRefusal;
use crate::ws_reconnect::ReconnectPlan;

pub const APPROVAL_LIMIT: Duration = Duration::from_secs(300);
pub const PLAN_LIMIT: Duration = Duration::from_secs(600);
pub const QUESTION_LIMIT: Duration = Duration::from_secs(600);
pub const PERSIST_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
pub enum PlanOutcome {
    Approved,
    Changes,
    TimedOut,
}

impl Callbacks {
    pub async fn approval(&self, _turn: &str, _id: &str, _key: &str) -> Result<(), ToolRefusal> {
        Err(ToolRefusal::Stopped)
    }

    pub async fn plan(
        &self,
        _turn: &str,
        _id: &str,
        _plan: ReconnectPlan,
    ) -> Result<PlanOutcome, ToolRefusal> {
        Err(ToolRefusal::Stopped)
    }

    pub async fn question(
        &self,
        _turn: &str,
        _id: &str,
        _input: Value,
        _can_replace: bool,
    ) -> Result<Value, ToolRefusal> {
        Err(ToolRefusal::Stopped)
    }
}
