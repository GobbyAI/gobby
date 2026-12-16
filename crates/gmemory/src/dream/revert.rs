use std::time::SystemTime;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{DreamApplyError, DreamStore};

impl DreamStore {
    pub async fn revert_run(
        &self,
        _run_id: Uuid,
        _now: SystemTime,
    ) -> Result<Value, DreamApplyError> {
        Ok(json!({}))
    }
}
