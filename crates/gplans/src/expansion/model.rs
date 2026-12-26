use serde_json::Value;

/// Normalize a model reply into a candidate expansion specification.
pub fn normalize_model_spec(
    _raw: &Value,
    _parent_task_id: &str,
    _parent_title: &str,
    _parent_description: &str,
    _plan_file: Option<&str>,
    _select_agent: impl Fn(&Value) -> Option<String>,
) -> Result<Value, String> {
    Ok(Value::Null)
}
