//! Dormant session-variable owner for native tool outcomes.

use chrono::{DateTime, SecondsFormat};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use gobby_core::tool_outcomes::hook_event_tool_outcome;
use gobby_sessions::counted_calls::{already_counted, remember_counted};
use gobby_sessions::open_tool_errors::{OpenToolError, normalize_open_tool_error_records};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ToolFailureObservation, is_wrapper_echo, observe_tool_failure};
use crate::event::HookEvent;

const OPEN_ERRORS: &str = "open_tool_errors";
/// The session's last counted failing call ids, so a replayed failure counts once.
const COUNTED_CALLS: &str = "open_tool_error_calls";

/// Apply an outcome to the session resolved by hook admission. A failure carrying the door's
/// call id (`lifecycle.request_id`) counts once per call id.
pub async fn track_tool_outcome(
    pool: &Pool,
    session_id: Uuid,
    event: &HookEvent,
) -> Result<(), SessionVariableError> {
    if is_wrapper_echo(&event.data) {
        return Ok(());
    }
    let mut data = Value::Object(event.data.clone());
    let outcome = hook_event_tool_outcome(&data, &Value::Object(event.metadata.clone()));
    data["is_failure"] = json!(outcome.succeeded() == Some(false));
    let call = event
        .lifecycle
        .request_id
        .as_deref()
        .filter(|id| !id.is_empty());
    pool.transaction(None, async |txn| {
        mutate_in(
            txn,
            session_id,
            &[OPEN_ERRORS, COUNTED_CALLS],
            false,
            |variables| ((), update(variables, &data, event.timestamp, call)),
        )
        .await
    })
    .await
}

fn update(
    variables: &mut Map<String, Value>,
    data: &Value,
    occurred_at: OffsetDateTime,
    call: Option<&str>,
) -> bool {
    let observation = observe_tool_failure(data);
    let Some(identity) = observation.identity() else {
        return false;
    };
    let mut records =
        normalize_open_tool_error_records(variables.get(OPEN_ERRORS).unwrap_or(&Value::Null));
    let matches = |record: &OpenToolError| {
        record.tool == identity.tool && record.target_key == identity.target
    };
    if let ToolFailureObservation::Failed { error, .. } = &observation {
        if call.is_some_and(|call| already_counted(variables, COUNTED_CALLS, call)) {
            return false;
        }
        let Some(timestamp) = DateTime::from_timestamp(occurred_at.unix_timestamp(), 0) else {
            return false;
        };
        let timestamp = timestamp.to_rfc3339_opts(SecondsFormat::Secs, false);
        if let Some(record) = records.iter_mut().find(|record| matches(record)) {
            record.error = error.expose().into();
            if timestamp > record.last_at {
                record.last_at = timestamp;
            }
            record.count = record.count.saturating_add(1);
        } else {
            records.extend(normalize_open_tool_error_records(&json!([{
                "tool": identity.tool,
                "target_key": identity.target,
                "error": error.expose(),
                "first_at": timestamp,
                "last_at": timestamp,
                "count": 1
            }])));
        }
        records = normalize_open_tool_error_records(&record_values(&records));
        if let Some(call) = call {
            remember_counted(variables, COUNTED_CALLS, call);
        }
    } else {
        let count = records.len();
        records.retain(|record| !matches(record));
        if records.len() == count {
            return false;
        }
    }
    variables.insert(OPEN_ERRORS.into(), record_values(&records));
    true
}

fn record_values(records: &[OpenToolError]) -> Value {
    Value::Array(records.iter().map(OpenToolError::to_json).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Duration;

    fn tool_outcome(path: &str, failure: bool, message: &str) -> Value {
        json!({
            "tool_name": "Read",
            "tool_input": {"file_path": path},
            "tool_output": message,
            "is_failure": failure
        })
    }

    #[test]
    fn native_tool_outcome_upserts_and_resolves_only_the_matching_target() {
        let start = OffsetDateTime::UNIX_EPOCH;
        let mut state = Map::from_iter([("unrelated".into(), json!({"kept": true}))]);
        let failed = tool_outcome("src/first.rs", true, "read failed");
        assert!(update(&mut state, &failed, start, None));
        let first = normalize_open_tool_error_records(&state[OPEN_ERRORS]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].tool, "Read");
        assert_eq!(first[0].count, 1);

        let other = tool_outcome("src/second.rs", true, "another read failed");
        assert!(update(&mut state, &other, start, None));
        let retry = tool_outcome("src/first.rs", true, "retry failed");
        assert!(update(&mut state, &retry, start + Duration::SECOND, None));
        let records = normalize_open_tool_error_records(&state[OPEN_ERRORS]);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].error_id, first[0].error_id);
        assert_eq!(records[1].count, 2);
        assert_eq!(records[1].first_at, first[0].first_at);
        assert!(records[1].last_at > records[1].first_at);
        assert!(records[1].error.contains("retry failed"));

        let succeeded = tool_outcome("src/first.rs", false, "read succeeded");
        assert!(update(&mut state, &succeeded, start, None));
        assert!(!update(&mut state, &succeeded, start, None));
        assert_eq!(
            normalize_open_tool_error_records(&state[OPEN_ERRORS]),
            [records[0].clone()]
        );
        assert_eq!(state["unrelated"], json!({"kept": true}));
    }

    #[test]
    fn native_tool_outcome_saturates_count_without_regressing_last_seen() {
        let start = OffsetDateTime::UNIX_EPOCH;
        let mut state = Map::new();
        let failed = tool_outcome("src/first.rs", true, "initial failure");
        assert!(update(&mut state, &failed, start + Duration::SECOND, None));
        state.get_mut(OPEN_ERRORS).unwrap()[0]["count"] = json!(999_999);
        let old = tool_outcome("src/first.rs", true, "older failure arrived late");
        assert!(update(&mut state, &old, start, None));
        let records = normalize_open_tool_error_records(&state[OPEN_ERRORS]);
        assert_eq!(records[0].count, 999_999);
        assert_eq!(records[0].last_at, records[0].first_at);
    }

    #[test]
    fn native_tool_outcome_ignores_wrapper_echoes_and_unmatched_success() {
        let mut state = Map::from_iter([("unrelated".into(), json!(true))]);
        let original = state.clone();
        let echo = json!({"tool_name": "mcp__gobby__call_tool", "is_failure": true});
        let succeeded = tool_outcome("src/first.rs", false, "read succeeded");

        assert!(!update(&mut state, &echo, OffsetDateTime::UNIX_EPOCH, None));
        assert!(!update(
            &mut state,
            &succeeded,
            OffsetDateTime::UNIX_EPOCH,
            None
        ));
        assert_eq!(state, original);
    }
}
