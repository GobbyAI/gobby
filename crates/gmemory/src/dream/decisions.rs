use serde_json::{Value, json};
use uuid::Uuid;

use super::{DreamStore, DreamStoreError};

/// The validated action, its proposals, and the evidence captured at selection.
pub struct DecisionDraft {
    pub proposals: Vec<Value>,
    pub effective_action: Value,
    pub candidate: Option<Value>,
}

#[derive(Debug, Clone, Copy)]
pub enum DecisionStatus {
    Planned,
    Applied,
    Noop,
    Skipped,
    Failed,
    Interrupted,
}

impl DreamStore {
    pub async fn stage_decisions(
        &self,
        _run_id: Uuid,
        _decisions: &[DecisionDraft],
    ) -> Result<Vec<Uuid>, DreamStoreError> {
        Ok(Vec::new())
    }

    pub async fn finish_decision(
        &self,
        _id: Uuid,
        _status: DecisionStatus,
        _outcome: &Value,
    ) -> Result<(), DreamStoreError> {
        Ok(())
    }

    pub async fn decision_status(&self, _id: Uuid) -> Result<Value, DreamStoreError> {
        Ok(json!({}))
    }

    pub async fn decision_page(
        &self,
        _run_id: Uuid,
        _offset: i64,
        _limit: i64,
    ) -> Result<Value, DreamStoreError> {
        Ok(json!({}))
    }
}
