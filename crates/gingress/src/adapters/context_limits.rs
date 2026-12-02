use serde_json::Value;

pub fn additional_context_limit(
    _provider: Option<&str>,
    _overrides: &Value,
    _global: &Value,
) -> usize {
    0
}

pub fn inline_context_budget(_limit: usize) -> usize {
    0
}
