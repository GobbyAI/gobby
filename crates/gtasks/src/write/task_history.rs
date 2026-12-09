//! The task attestation history codec (`tasks/attestations.py:89-202`): the stored record
//! decoder, the ordered reader and the history check. Task detail reads, task backup and
//! restore, and the close-gate attestation endpoints share it.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Row};
use uuid::Uuid;

use crate::detail::ReadError;

/// `list_attestations` as `model_dump(mode="json")` records in sequence order
/// (`tasks/attestations.py:73-202`). Bodies are stored `model_dump_json()` output, so each
/// record is its stored body with absent defaults filled, in the model's field order.
pub(crate) async fn records(client: &Client, task_id: &str) -> Result<Vec<Value>, ReadError> {
    let rows = client
        .query(
            "SELECT id::text, task_id::text, author, body FROM task_comments
             WHERE task_id = $1::text::uuid AND author_type = 'task_attestation'",
            &[&task_id],
        )
        .await?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        records.push(stored_record(&row)?);
    }
    records.sort_by_key(|record| record["sequence"].as_i64().unwrap_or_default());
    validate_history(task_id, &records)?;
    Ok(records)
}

const IDENTITY_MISMATCH: &str = "attestation identity disagrees with stored provenance";

/// `_stored_record` (`tasks/attestations.py:183-191`) with the shape checks its model needs.
pub(crate) fn stored_record(row: &Row) -> Result<Value, ReadError> {
    let invalid = || ReadError::Integrity("stored attestation body is invalid".to_owned());
    let body: String = row.try_get("body")?;
    let Ok(Value::Object(record)) = serde_json::from_str::<Value>(&body) else {
        return Err(invalid());
    };
    let record = attestation_record(record).ok_or_else(invalid)?;
    let provenance: [String; 3] = [row.try_get(0)?, row.try_get(1)?, row.try_get(2)?];
    if ["id", "task_id", "session_id"]
        .iter()
        .zip(&provenance)
        .any(|(key, stored)| record[*key] != stored.as_str())
    {
        return Err(ReadError::Integrity(IDENTITY_MISMATCH.to_owned()));
    }
    Ok(record)
}

/// One attestation as `model_dump(mode="json")`: the shape its model needs, absent defaults
/// filled, in the model's field order. `None` when the shape is invalid.
pub(crate) fn attestation_record(mut record: Map<String, Value>) -> Option<Value> {
    for key in [
        "kind",
        "result",
        "summary",
        "id",
        "task_id",
        "session_id",
        "agent_definition",
        "agent_definition_hash",
        "created_at",
    ] {
        if !record.get(key).is_some_and(Value::is_string) {
            return None;
        }
    }
    if !record
        .get("sequence")
        .and_then(Value::as_i64)
        .is_some_and(|n| n > 0)
        || !record
            .get("agent_capabilities")
            .is_some_and(Value::is_array)
    {
        return None;
    }
    for (key, default) in [
        ("evidence", json!({})),
        ("reference", Value::Null),
        ("supersedes_id", Value::Null),
        ("idempotency_key", Value::Null),
    ] {
        record.entry(key).or_insert(default);
    }
    // `model_dump` writes the model's field order (`tasks/attestations.py:38-80`). Each key
    // moves with its value unchanged; a key the model does not name follows them.
    let mut ordered = Map::new();
    for key in [
        "kind",
        "result",
        "summary",
        "evidence",
        "reference",
        "supersedes_id",
        "idempotency_key",
        "id",
        "task_id",
        "sequence",
        "session_id",
        "agent_definition",
        "agent_definition_hash",
        "agent_capabilities",
        "created_at",
    ] {
        if let Some(value) = record.remove(key) {
            ordered.insert(key.to_owned(), value);
        }
    }
    ordered.append(&mut record);
    Some(Value::Object(ordered))
}

/// `_is_canonical_uuid` (`tasks/attestations.py:168-172`).
fn canonical_uuid(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| Uuid::parse_str(text).is_ok_and(|id| id.to_string() == text))
}

/// `validate_attestation_history` (`tasks/attestations.py:137-165`).
pub(crate) fn validate_history(task_id: &str, history: &[Value]) -> Result<(), ReadError> {
    let fail = |message: &str| Err(ReadError::Integrity(message.to_owned()));
    if !canonical_uuid(&json!(task_id)) {
        return fail("attestation task identity must be a canonical UUID");
    }
    let mut seen: Vec<&Value> = Vec::new();
    let mut superseded: HashSet<&str> = HashSet::new();
    let mut keys: HashSet<(&str, &str)> = HashSet::new();
    for (index, record) in history.iter().enumerate() {
        if !["id", "task_id", "session_id"]
            .iter()
            .all(|key| canonical_uuid(&record[*key]))
        {
            return fail("attestation provenance identities must be canonical UUIDs");
        }
        let id = record["id"].as_str().unwrap_or_default();
        let session = record["session_id"].as_str().unwrap_or_default();
        let expected = i64::try_from(index + 1).unwrap_or(i64::MAX);
        if record["task_id"] != task_id
            || record["sequence"].as_i64() != Some(expected)
            || seen.iter().any(|earlier| earlier["id"] == id)
        {
            return fail("attestation history identity or sequence is invalid");
        }
        if let Some(key) = record["idempotency_key"].as_str()
            && !keys.insert((session, key))
        {
            return fail("attestation history repeats an idempotency key");
        }
        if let Some(target) = record["supersedes_id"].as_str() {
            let original = seen.iter().find(|earlier| earlier["id"] == target);
            let valid = original.is_some_and(|original| {
                !superseded.contains(target)
                    && original["kind"] == record["kind"]
                    && original["session_id"] == record["session_id"]
            });
            if !valid {
                return fail("attestation history has an invalid correction");
            }
            superseded.insert(target);
        }
        seen.push(record);
    }
    Ok(())
}
