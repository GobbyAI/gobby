//! Pipeline definition normalization.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;

pub fn parse_yaml(_text: &str) -> Result<Value, DomainError> {
    Err(unavailable())
}

pub fn normalize(_value: Value) -> Result<Value, DomainError> {
    Err(unavailable())
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Pipeline model is unavailable",
    )
}
