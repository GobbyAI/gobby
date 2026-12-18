//! Dormant tool bodies for coordination waits.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::CoordinationWait;

pub fn coordination_wait_payload(_owner: Uuid, _wait: &CoordinationWait) -> Value {
    Value::Null
}

pub async fn cancel_coordination_wait(
    _pool: &Pool,
    _session: Option<Uuid>,
    _wait_id: &str,
) -> Result<Value, DomainError> {
    Ok(Value::Null)
}
