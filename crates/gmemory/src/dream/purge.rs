use std::time::SystemTime;

use uuid::Uuid;

use super::{DreamApplyError, DreamStore};

#[derive(Debug, Clone, Copy)]
pub enum DreamHiddenAction {
    Delete,
    Review,
}

impl DreamStore {
    pub async fn purge_dream_hidden(
        &self,
        _action: DreamHiddenAction,
        _older_than_days: i32,
        _now: SystemTime,
    ) -> Result<Vec<Uuid>, DreamApplyError> {
        Ok(Vec::new())
    }
}
