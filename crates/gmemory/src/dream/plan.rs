use std::{collections::HashSet, time::SystemTime};

use chrono::DateTime;
use serde_json::{Value, json};
use uuid::Uuid;

use super::DreamApplyError;
use crate::write::policy::py_strip;

/// Effective action after planner proposal normalization.
#[derive(Debug, Clone)]
pub enum DreamAction {
    Keep,
    Review,
    Delete,
    Refresh {
        content: String,
        tags: Option<Vec<String>>,
    },
    Promote,
}

/// An effective action and the exact candidate state selected by the planner.
#[derive(Debug, Clone)]
pub struct PlannedAction {
    pub memory_id: Uuid,
    pub project_id: Uuid,
    pub is_global: bool,
    pub updated_at: SystemTime,
    pub due_version: i64,
    pub action: DreamAction,
    pub decision_id: Option<Uuid>,
}

impl PlannedAction {
    pub(super) fn effective_action(&self) -> &DreamAction {
        match (&self.action, self.is_global) {
            (DreamAction::Promote, true) => &DreamAction::Keep,
            (action, _) => action,
        }
    }

    /// Compare the mutation payload and every selected-row fence field. The ledger
    /// also stores rationale and planner evidence, which do not authorize writes.
    pub(super) fn matches_decision(&self, action: &Value, candidate: &Value) -> bool {
        let effective = self.effective_action();
        let id = json!(self.memory_id);
        let updated_at = candidate["updated_at"]
            .as_str()
            .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
            .map(SystemTime::from);
        action["action"] == effective.as_str()
            && action["memory_id"] == id
            && candidate["id"] == id
            && candidate["project_id"] == json!(self.project_id)
            && candidate["is_global"] == self.is_global
            && candidate["dream_due_version"] == self.due_version
            && updated_at == Some(self.updated_at)
            && match effective {
                DreamAction::Refresh { content, tags } => {
                    action["content"].as_str().map(py_strip) == Some(py_strip(content))
                        && action["tags"] == json!(tags)
                }
                _ => true,
            }
    }
}

pub(super) fn validate(actions: &[PlannedAction]) -> Result<(), DreamApplyError> {
    let mut memories = HashSet::with_capacity(actions.len());
    let mut decisions = HashSet::new();
    for action in actions {
        if !memories.insert(action.memory_id)
            || action.decision_id.is_some_and(|id| !decisions.insert(id))
            || matches!(&action.action, DreamAction::Refresh { content, .. } if py_strip(content).is_empty())
        {
            return Err(DreamApplyError::InvalidPlan);
        }
    }
    Ok(())
}
