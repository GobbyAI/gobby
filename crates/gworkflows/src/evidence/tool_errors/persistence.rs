//! Dormant session-variable owner for native tool outcomes.

use chrono::{DateTime, SecondsFormat};
use gobby_core::json::Json;
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use gobby_core::tool_error_text::extract_error_snippet;
use gobby_core::tool_outcomes::{classify_raw_tool_result, hook_event_tool_outcome};
use gobby_sessions::counted_calls::{already_counted, remember_counted};
use gobby_sessions::open_tool_errors::{OpenToolError, normalize_open_tool_error_records};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    OpenToolErrorIdentity, ToolFailureObservation, gateway_identity, is_wrapper_echo,
    observe_tool_failure,
};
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

/// Track one authorized, executed gateway result. Caller and dispatched identities
/// can differ after policy rewrite, and their record changes commit together.
pub async fn track_executed_gateway_outcome(
    pool: &Pool,
    session: Uuid,
    caller: (&str, &str, &Map<String, Value>),
    dispatched: (&str, &str, &Map<String, Value>),
    result: &Value,
    deadline: Instant,
) -> Result<(), SessionVariableError> {
    let caller = gateway_identity(caller.0, caller.1, caller.2);
    let final_call = gateway_identity(dispatched.0, dispatched.1, dispatched.2);
    let prior = (caller != final_call).then_some(&caller);
    let error = (classify_raw_tool_result(result).succeeded() == Some(false))
        .then(|| extract_error_snippet(&Json::from(result)));
    let now = OffsetDateTime::now_utc();
    pool.transaction_until(deadline, None, async |txn| {
        mutate_in(txn, session, &[OPEN_ERRORS], false, |variables| {
            (
                (),
                apply(variables, &final_call, prior, error.as_deref(), now, None),
            )
        })
        .await
    })
    .await
}

/// Revalidate the admitted caller under the variable mutation lock and update its exact
/// tool/target evidence within the caller's captured write fence.
pub async fn track_pre_dispatch_failure(
    pool: &Pool,
    caller: (Uuid, Uuid, Uuid, OffsetDateTime),
    identity: &OpenToolErrorIdentity,
    message: &str,
    deadline: Instant,
) -> Result<bool, SessionVariableError> {
    let (session_id, project, machine, created_at) = caller;
    let Some(created_at) =
        DateTime::from_timestamp(created_at.unix_timestamp(), created_at.nanosecond())
    else {
        return Ok(false);
    };
    let now = OffsetDateTime::now_utc();
    pool.transaction_until(deadline, None, async |txn| {
        txn.acquire_lock(&SessionVariableMutation { session_id })
            .await?;
        let bound = txn
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3
             AND created_at = $4 FOR SHARE",
                &[&session_id, &project, &machine, &created_at],
            )
            .await?;
        if bound.is_none() {
            return Ok(false);
        }
        mutate_in(txn, session_id, &[OPEN_ERRORS], false, |variables| {
            (
                true,
                apply(variables, identity, None, Some(message), now, None),
            )
        })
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
    let error = match &observation {
        ToolFailureObservation::Failed { error, .. } => Some(error.expose()),
        _ => None,
    };
    apply(variables, identity, None, error, occurred_at, call)
}

fn apply(
    variables: &mut Map<String, Value>,
    identity: &OpenToolErrorIdentity,
    prior: Option<&OpenToolErrorIdentity>,
    error: Option<&str>,
    occurred_at: OffsetDateTime,
    call: Option<&str>,
) -> bool {
    let mut records =
        normalize_open_tool_error_records(variables.get(OPEN_ERRORS).unwrap_or(&Value::Null));
    let count = records.len();
    if let Some(prior) = prior {
        records.retain(|record| record.tool != prior.tool || record.target_key != prior.target);
    }
    let matches = |record: &OpenToolError| {
        record.tool == identity.tool && record.target_key == identity.target
    };
    if let Some(error) = error {
        if call.is_some_and(|call| already_counted(variables, COUNTED_CALLS, call)) {
            return false;
        }
        let Some(timestamp) = DateTime::from_timestamp(occurred_at.unix_timestamp(), 0) else {
            return false;
        };
        let timestamp = timestamp.to_rfc3339_opts(SecondsFormat::Secs, false);
        if let Some(record) = records.iter_mut().find(|record| matches(record)) {
            record.error = error.into();
            if timestamp > record.last_at {
                record.last_at = timestamp;
            }
            record.count = record.count.saturating_add(1);
        } else {
            records.extend(normalize_open_tool_error_records(&json!([{
                "tool": identity.tool,
                "target_key": identity.target,
                "error": error,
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
