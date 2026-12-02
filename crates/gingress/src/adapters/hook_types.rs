use serde_json::Value;

pub fn project_payload(_direction: &str, _hook_type: &str, _payload: &Value) -> Option<Value> {
    None
}
