use serde_json::Value;

pub mod capabilities;
pub mod context_delivery;
pub mod context_limits;
pub mod degradation;
pub mod hook_types;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdapterKind {
    ClaudeCode,
    CodexHooks,
    Droid,
    Grok,
    Agy,
    Git,
}

pub fn select(_source: &str) -> Option<AdapterKind> {
    None
}

pub fn first_hook_metadata_lines(_metadata: &Value) -> Vec<String> {
    Vec::new()
}

pub fn response_reason(_decision: &str, _reason: Option<&str>) -> Option<&'static str> {
    None
}
