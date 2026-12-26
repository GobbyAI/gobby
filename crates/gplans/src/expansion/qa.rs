use serde_json::{Value, json};

/// Checks the minimum compiled expansion shape.
pub fn check_shape(compiled_spec: &Value) -> Value {
    let mut errors = Vec::new();
    for field in ["tasks", "phases"] {
        match compiled_spec[field].as_array() {
            Some(items) if !items.is_empty() => {
                if items.iter().any(|item| !item.is_object()) {
                    errors.push(format!("Compiled spec {field} must be objects"));
                }
            }
            _ => errors.push(format!(
                "Compiled spec must include a non-empty {field} list"
            )),
        }
    }
    if let Some(dependencies) = compiled_spec.get("dependencies") {
        match dependencies.as_array() {
            Some(items) if items.iter().any(|item| !item.is_object()) => {
                errors.push("Compiled spec dependencies must be objects".to_owned());
            }
            None => {
                errors.push("Compiled spec dependencies must be a list when present".to_owned())
            }
            _ => {}
        }
    }
    let valid = errors.is_empty();
    json!({"valid": valid, "passed": valid, "errors": errors, "warnings": [], "details": {}})
}

/// Builds the compile phase QA checkpoint.
pub fn compile_qa_checkpoint(compiled_spec: &Value) -> Value {
    let check = check_shape(compiled_spec);
    let mut checkpoint = check.clone();
    checkpoint["details"] = json!({"check_0": check});
    checkpoint
}
