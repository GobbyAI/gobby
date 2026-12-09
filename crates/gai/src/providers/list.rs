//! Provider list data projection, independent of HTTP routing.

use serde_json::{Value, json};

use super::health::WebChatHealth;
use crate::AiState;

/// The provider catalog's list body. This pre-red seam is not mounted on a route.
pub async fn provider_list_data(_ai: &AiState, _health: &dyn WebChatHealth) -> Value {
    json!({"providers": []})
}
