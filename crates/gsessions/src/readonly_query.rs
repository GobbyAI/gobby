//! Dormant entry point for bounded, read-only queries.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;

pub async fn query_readonly(
    _pool: &Pool,
    _sql: &str,
    _params: &[Value],
    _limit: Option<&Value>,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Read-only queries are unavailable",
    ))
}
