//! The receipt-local wire payload. Its merge and accessors are implemented with the effects pass.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Python-compatible staged values. Field validation belongs to the receipt consumer:
/// a malformed known value must not prevent reading the other fields of a stored payload.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StagedEffects {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_context_ids: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_message_ids: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_message_session_id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_variables: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_set_variables: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_context: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
