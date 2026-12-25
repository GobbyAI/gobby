//! Interaction requests scoped to the currently running turn.
use std::fmt;
use std::time::Duration;

use serde_json::Value;

use super::state::Callbacks;
use crate::turn_hooks::ToolRefusal;
use crate::ws_config::ChatMode;
use crate::ws_reconnect::ReconnectPlan;

pub const APPROVAL_LIMIT: Duration = Duration::from_secs(300);
pub const PLAN_LIMIT: Duration = Duration::from_secs(600);
pub const QUESTION_LIMIT: Duration = Duration::from_secs(600);
pub const PERSIST_LIMIT: Duration = Duration::from_secs(5);

#[derive(PartialEq, Eq)]
pub enum PlanOutcome {
    Approved,
    Changes(Option<String>),
    TimedOut,
}

impl fmt::Debug for PlanOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Approved => "Approved",
            Self::Changes(_) => "Changes",
            Self::TimedOut => "TimedOut",
        })
    }
}

pub fn extract_marked_plan(_text: &str) -> Option<&str> {
    None
}

pub fn should_supersede_pending_plan(
    _current: Option<(&str, bool)>,
    _text: &str,
    _structured: bool,
) -> bool {
    false
}

#[derive(Default)]
pub struct PlanState {
    pending_mode: Option<ChatMode>,
}

impl PlanState {
    pub fn set_mode(&mut self, _mode: ChatMode) {}

    pub fn request_changes(&mut self, _feedback: Option<&str>) {}

    pub fn clear_feedback(&mut self) {}

    pub fn approve(&mut self, _mode: ChatMode) {}

    pub fn context(&self, _mode: ChatMode) -> Option<String> {
        None
    }

    pub fn take_approved_mode(&mut self, _mode: ChatMode) -> Option<ChatMode> {
        self.pending_mode.take()
    }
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
