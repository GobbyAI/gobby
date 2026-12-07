//! Notification payload normalization helpers (`_normalization_notifications.py`).

use super::pyre::py_strip;
use serde_json::{Map, Value};

const NOTIFICATION_TYPE_FIELDS: [&str; 5] =
    ["notification_type", "notificationType", "type", "level", "severity"];
const NOTIFICATION_MESSAGE_FIELDS: [&str; 3] = ["message", "title", "reason"];
const NOTIFICATION_SEVERITY_VALUES: [&str; 3] = ["info", "warning", "error"];
const DEFAULT_NOTIFICATION_TYPE: &str = "general";
const DEFAULT_NOTIFICATION_MESSAGE: &str = "Notification event received";

/// `_normalization_notifications._non_empty_string` (:13).
fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    let normalized = py_strip(value?.as_str()?);
    (!normalized.is_empty()).then_some(normalized)
}

fn first_non_empty<'a>(data: &'a Map<String, Value>, fields: &[&str]) -> Option<&'a str> {
    fields
        .iter()
        .find_map(|field| non_empty_string(data.get(*field)))
}

/// `_normalization_notifications.notification_type_from_payload` (:24).
pub(crate) fn notification_type_from_payload(data: &Map<String, Value>) -> &str {
    first_non_empty(data, &NOTIFICATION_TYPE_FIELDS).unwrap_or(DEFAULT_NOTIFICATION_TYPE)
}

/// `_normalization_notifications.notification_message_from_payload` (:33).
pub(crate) fn notification_message_from_payload(data: &Map<String, Value>) -> &str {
    first_non_empty(data, &NOTIFICATION_MESSAGE_FIELDS).unwrap_or(DEFAULT_NOTIFICATION_MESSAGE)
}

/// `_normalization_notifications._notification_severity_from_payload` (:42).
pub(crate) fn notification_severity_from_payload(
    data: &Map<String, Value>,
) -> Option<&'static str> {
    ["severity", "level"].into_iter().find_map(|field| {
        // Python's `str.lower`; no non-ASCII lowercase mapping yields a severity word.
        let normalized = non_empty_string(data.get(field))?.to_lowercase();
        NOTIFICATION_SEVERITY_VALUES
            .into_iter()
            .find(|known| *known == normalized)
    })
}

/// `_normalization_notifications.normalize_notification_input` (:55): backfills in place.
pub(crate) fn normalize_notification_input(data: &mut Map<String, Value>) {
    let notification_type = notification_type_from_payload(data).to_owned();
    data.insert(
        "notification_type".to_owned(),
        Value::String(notification_type),
    );
    let message = notification_message_from_payload(data).to_owned();
    data.insert("message".to_owned(), Value::String(message));
    if let Some(severity) = notification_severity_from_payload(data) {
        data.insert("severity".to_owned(), Value::String(severity.to_owned()));
    }
}
