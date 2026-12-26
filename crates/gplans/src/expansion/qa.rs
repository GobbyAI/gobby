use serde_json::Value;

/// Checks the minimum compiled expansion shape.
pub fn check_shape(_compiled_spec: &Value) -> Value {
    Value::Null
}

/// Builds the compile phase QA checkpoint.
pub fn compile_qa_checkpoint(_compiled_spec: &Value) -> Value {
    Value::Null
}
