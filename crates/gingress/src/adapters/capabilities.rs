use serde_json::Value;

pub fn capability_profile(_source: &str) -> Option<Value> {
    None
}

pub fn hook_supports_model_context(_source: &str, _event_type: &str, _metadata: &Value) -> bool {
    false
}

pub fn present_unsupported_response_fields(
    _response: &Value,
    _hook: Option<(&str, &str)>,
) -> Vec<&'static str> {
    Vec::new()
}
