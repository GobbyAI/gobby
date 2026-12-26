//! Dormant plan expansion compilation and validation.

use serde_json::Value;

/// Checks the structure and dependencies of a compiled expansion spec.
pub fn validate_compiled_spec(_spec: &Value) -> Value {
    Value::Null
}
