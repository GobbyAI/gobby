//! Dormant session-variable owner for native tool outcomes.

use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use super::observe_tool_failure;
use crate::event::HookEvent;

const OPEN_ERRORS: &str = "open_tool_errors";

/// Apply an outcome to the session resolved by hook admission.
pub async fn track_tool_outcome(
    pool: &Pool,
    session_id: Uuid,
    event: &HookEvent,
) -> Result<(), SessionVariableError> {
    let mut data = event.data.clone();
    data.insert(
        "is_failure".into(),
        event
            .metadata
            .get("is_failure")
            .cloned()
            .unwrap_or_default(),
    );
    let data = Value::Object(data);
    pool.transaction(None, async |txn| {
        mutate_in(txn, session_id, &[OPEN_ERRORS], false, |variables| {
            ((), update(variables, &data, event.timestamp))
        })
        .await
    })
    .await
}

fn update(_variables: &mut Map<String, Value>, data: &Value, _occurred_at: OffsetDateTime) -> bool {
    let _observation = observe_tool_failure(data);
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use gobby_sessions::open_tool_errors::normalize_open_tool_error_records;
    use serde_json::json;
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
        assert!(update(&mut state, &failed, start));
        let first = normalize_open_tool_error_records(&state[OPEN_ERRORS]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].tool, "Read");
        assert_eq!(first[0].count, 1);

        let other = tool_outcome("src/second.rs", true, "another read failed");
        assert!(update(&mut state, &other, start));
        let retry = tool_outcome("src/first.rs", true, "retry failed");
        assert!(update(&mut state, &retry, start + Duration::SECOND));
        let records = normalize_open_tool_error_records(&state[OPEN_ERRORS]);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].error_id, first[0].error_id);
        assert_eq!(records[1].count, 2);
        assert_eq!(records[1].first_at, first[0].first_at);
        assert!(records[1].last_at > records[1].first_at);
        assert!(records[1].error.contains("retry failed"));

        let succeeded = tool_outcome("src/first.rs", false, "read succeeded");
        assert!(update(&mut state, &succeeded, start));
        assert!(!update(&mut state, &succeeded, start));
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
        assert!(update(&mut state, &failed, start + Duration::SECOND));
        state.get_mut(OPEN_ERRORS).unwrap()[0]["count"] = json!(999_999);
        let old = tool_outcome("src/first.rs", true, "older failure arrived late");
        assert!(update(&mut state, &old, start));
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

        assert!(!update(&mut state, &echo, OffsetDateTime::UNIX_EPOCH));
        assert!(!update(&mut state, &succeeded, OffsetDateTime::UNIX_EPOCH));
        assert_eq!(state, original);
    }
}
