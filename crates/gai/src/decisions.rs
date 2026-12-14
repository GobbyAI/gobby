use serde_json::Value;

use crate::AiState;

/// Evaluate the named questions and return the answers in input order.
pub async fn evaluate(
    _ai: &AiState,
    _state: &Value,
    _questions: &[(String, Value)],
) -> Vec<(String, Value)> {
    Vec::new()
}
