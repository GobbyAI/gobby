//! Pure projection of already-resolved ordinary observation events.

use gobby_workflows::event::{HookEventType, HookResponse};
use serde_json::{Map, Value};

/// Project the display name, optional platform session label, and empty response.
/// This helper does not select or dispatch handlers.
pub fn neutral_observation_response(
    event_type: HookEventType,
    metadata: &Map<String, Value>,
) -> (String, Option<&str>, HookResponse) {
    let name = event_type.as_str().to_ascii_uppercase();
    let session = metadata
        .get("_platform_session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    (name, session, HookResponse::default())
}
