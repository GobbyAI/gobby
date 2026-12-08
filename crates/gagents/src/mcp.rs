//! Typed checkouts MCP entry point, awaiting the native delete implementation.

use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::FamilyContext;
use serde_json::Value;
use uuid::Uuid;

/// MCP delete rows; the front-door activation binds this entry point later.
pub async fn call(
    _context: &FamilyContext,
    _project: Uuid,
    _caller: &Caller,
    _server: &str,
    _tool: &str,
    _arguments: &Value,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "not_implemented",
    ))
}
