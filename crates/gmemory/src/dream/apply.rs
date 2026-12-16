use std::time::SystemTime;

use gobby_core::postgres_pool::TransactionError;
use serde_json::Value;
use uuid::Uuid;

use super::{DreamStore, PlannedAction};

#[derive(Debug, thiserror::Error)]
pub enum DreamApplyError {
    #[error("invalid dream plan")]
    InvalidPlan,
    #[error("dream action transaction failed")]
    Transaction(#[from] TransactionError),
}

#[derive(Debug)]
pub struct AppliedAction {
    pub snapshot_id: i32,
    pub before: Value,
    pub after: Value,
}

impl DreamStore {
    pub async fn apply_plan(
        &self,
        _run_id: Uuid,
        _actions: &[PlannedAction],
        _stamp: SystemTime,
    ) -> Result<Vec<Option<AppliedAction>>, DreamApplyError> {
        Ok(Vec::new())
    }
}
