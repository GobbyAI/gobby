//! `_load_task_backup` (`sync/tasks.py:195-341`): the whole backup is parsed and validated
//! before any database access. Every refusal is [`WriteError::Restore`] with Python's text.

use std::collections::HashSet;
use std::io::Read;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::write::WriteError;
use crate::write::task_history::{attestation_record, validate_history};

/// The task states (`TASK_STATES`, `state_semantics.py:15`), sorted.
const STATES: [&str; 7] = [
    "blocked",
    "closed",
    "deferred",
    "escalated",
    "in_progress",
    "needs_human",
    "open",
];

/// A validated review block (`deserialize_task_review`, `task_review_serialization.py:51-78`).
pub(super) struct Review {
    pub status: String,
    pub feedback: Option<String>,
    pub fail_count: i64,
    pub epoch: i64,
    pub criteria: Option<String>,
    pub override_reason: Option<String>,
}

/// One validated backup line.
pub(super) struct Loaded {
    pub data: Map<String, Value>,
    pub state: Map<String, Value>,
    pub review: Review,
    /// The attestation history as `model_dump(mode="json")` records.
    pub history: Vec<Value>,
}

impl Loaded {
    pub fn id(&self) -> &str {
        self.data["id"].as_str().unwrap_or_default()
    }

    /// `data.get(key, state.get(key))`: the record's own key wins even when null.
    pub fn field_or_state(&self, key: &str) -> &Value {
        self.data
            .get(key)
            .or_else(|| self.state.get(key))
            .unwrap_or(&Value::Null)
    }
}

/// `_parse_timestamp` (`sync/tasks.py:37-60`): ISO 8601 with `Z` or an offset; a naive
/// value is UTC.
pub(super) fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    let text = value.as_str()?;
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Some(time.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(time) = DateTime::parse_from_str(text, format) {
            return Some(time.with_timezone(&Utc));
        }
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(time) = NaiveDateTime::parse_from_str(text, format) {
            return Some(time.and_utc());
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|time| time.and_utc())
}

/// Python's `repr` of a scalar, for the messages that quote a value.
fn repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{text}'"),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    }
}

/// Reads and validates every line of the admitted backup `file` of `project`. Every record
/// must belong to `project`, so a restore never writes another project's task; Python's
/// restore does not check this.
pub(super) fn load(mut file: impl Read, project: Uuid) -> Result<Vec<Loaded>, WriteError> {
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| WriteError::Restore(format!("Failed to read task backup: {error}")))?;
    let project = project.to_string();
    let owner = Value::String(project.clone());
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let number = index + 1;
        let refuse =
            |message: String| WriteError::Restore(format!("Task backup line {number}: {message}"));
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            return Err(WriteError::Restore(format!(
                "Invalid JSON in task backup on line {number}"
            )));
        };
        let Value::Object(data) = parsed else {
            return Err(refuse("record must be an object".to_owned()));
        };
        if data.get("project_id") != Some(&owner) {
            return Err(refuse(format!("record must belong to project {project}")));
        }
        records.push(record(data, &mut seen).map_err(refuse)?);
    }
    Ok(records)
}

fn uuid_field(data: &Map<String, Value>, field: &str, required: bool) -> Result<(), String> {
    check_uuid(data.get(field).unwrap_or(&Value::Null), field, required)
}

/// `_validate_uuid` (`sync/tasks.py:195-207`).
fn check_uuid(value: &Value, field: &str, required: bool) -> Result<(), String> {
    if value.is_null() && !required {
        return Ok(());
    }
    let Some(text) = value.as_str() else {
        return Err(format!("{field} must be a UUID string"));
    };
    let Ok(id) = Uuid::parse_str(text) else {
        return Err(format!("{field} is not a valid UUID: {text}"));
    };
    if id.to_string() != text {
        return Err(format!("{field} must be a canonical UUID"));
    }
    Ok(())
}

fn record(data: Map<String, Value>, seen: &mut HashSet<String>) -> Result<Loaded, String> {
    if data.contains_key("_deleted") {
        return Err("tombstone records are not supported".to_owned());
    }
    uuid_field(&data, "id", true)?;
    let id = data["id"].as_str().unwrap_or_default().to_owned();
    if !seen.insert(id.clone()) {
        return Err(format!("duplicate id {id}"));
    }
    if !data
        .get("title")
        .and_then(Value::as_str)
        .is_some_and(|title| !title.trim().is_empty())
    {
        return Err("title must be non-empty".to_owned());
    }
    for field in ["created_at", "updated_at"] {
        let value = data.get(field).unwrap_or(&Value::Null);
        if !value.is_string() {
            return Err(format!("{field} must be an ISO timestamp"));
        }
        if parse_timestamp(value).is_none() {
            return Err(format!("invalid {field} timestamp"));
        }
    }
    let state = match data.get("state") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(state)) => state.clone(),
        Some(_) => return Err("state must be an object".to_owned()),
    };
    let either = |key: &str| {
        data.get(key)
            .or_else(|| state.get(key))
            .unwrap_or(&Value::Null)
    };
    for field in ["closed_at", "escalated_at", "follow_up_at"] {
        let value = either(field);
        if !value.is_null() && parse_timestamp(value).is_none() {
            return Err(format!("invalid {field} timestamp"));
        }
    }
    if let Some(name) = state.get("name")
        && !name.as_str().is_some_and(|name| STATES.contains(&name))
    {
        return Err(format!(
            "Unknown task state {}; expected one of: {}",
            repr(name),
            STATES.join(", ")
        ));
    }
    let hold = state.get("hold_state").unwrap_or(&Value::Null);
    if !hold.is_null() {
        if !hold
            .as_str()
            .is_some_and(|hold| matches!(hold, "needs_human" | "deferred"))
        {
            return Err(format!("Unknown task hold state: {}", repr(hold)));
        }
        if hold == "deferred" && state.get("follow_up_at").is_none_or(Value::is_null) {
            return Err("Deferred tasks require a follow-up date".to_owned());
        }
    }
    if truthy(either("closed_at"))
        && !either("closed_reason")
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty() && reason.chars().count() <= 120)
    {
        return Err("Task close reason must be nonblank text of at most 120 characters".to_owned());
    }
    for field in [
        "project_id",
        "parent_id",
        "created_in_session_id",
        "claimed_by_session_id",
        "closed_in_session_id",
    ] {
        uuid_field(&data, field, false)?;
    }
    for field in ["owner_session_id", "closed_in_session_id"] {
        let value = state.get(field).unwrap_or(&Value::Null);
        check_uuid(value, &format!("state.{field}"), false)?;
    }
    for field in ["deps_on", "commits", "labels"] {
        match data.get(field) {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                if field != "deps_on" && !items.iter().all(Value::is_string) {
                    return Err(format!("{field} entries must be strings"));
                }
            }
            Some(_) => return Err(format!("{field} must be a list")),
        }
    }
    for dependency in data
        .get("deps_on")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        check_uuid(dependency, "deps_on entry", true)?;
    }
    if data.contains_key("validation") {
        return Err("retired validation object".to_owned());
    }
    if data
        .get("review")
        .is_some_and(|review| !review.is_null() && !review.is_object())
    {
        return Err("review must be an object".to_owned());
    }
    let review = review(data.get("review"))?;
    let history = attestations(data.get("attestations"), &id)?;
    if let Some(seq) = data.get("seq_num")
        && !seq.is_null()
        && !seq
            .as_i64()
            .is_some_and(|seq| (1..=i64::from(i32::MAX)).contains(&seq))
    {
        return Err("seq_num must be a positive integer within the stored range".to_owned());
    }
    Ok(Loaded {
        data,
        state,
        review,
        history,
    })
}

/// Python truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn optional_text(review: &Map<String, Value>, field: &str) -> Result<Option<String>, String> {
    match review.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("review.{field} must be a string or null")),
    }
}

/// `deserialize_task_review` (`task_review_serialization.py:51-78`) plus the legacy step
/// evidence refusal.
fn review(value: Option<&Value>) -> Result<Review, String> {
    let empty = Map::new();
    let review = value.and_then(Value::as_object).unwrap_or(&empty);
    if review.contains_key("state") {
        return Err("review uses status, not the retired state field".to_owned());
    }
    let status = review.get("status").map_or(Some("pending"), Value::as_str);
    let Some(status @ ("pending" | "valid" | "invalid" | "error")) = status else {
        return Err("review.status must be pending, valid, invalid, or error".to_owned());
    };
    let fail_count = match review.get("fail_count") {
        None => Some(0),
        Some(value) => value.as_i64().filter(|count| *count >= 0),
    }
    .ok_or("review.fail_count must be a nonnegative integer")?;
    let epoch = match review.get("epoch") {
        None => Some(1),
        Some(value) => value.as_i64().filter(|epoch| *epoch >= 1),
    }
    .ok_or("review.epoch must be a positive integer")?;
    let result = Review {
        status: status.to_owned(),
        feedback: optional_text(review, "feedback")?,
        fail_count,
        epoch,
        criteria: optional_text(review, "criteria")?,
        override_reason: optional_text(review, "override_reason")?,
    };
    if review.contains_key("step_records") {
        return Err(
            "Legacy step evidence must be converted before restoring this backup".to_owned(),
        );
    }
    Ok(result)
}

/// `deserialize_task_attestations` (`task_review_serialization.py:33-48`).
fn attestations(value: Option<&Value>, task_id: &str) -> Result<Vec<Value>, String> {
    let entries = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(entries)) => entries,
        Some(_) => return Err("attestations must be a list".to_owned()),
    };
    let mut history = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let record = entry
            .as_object()
            .cloned()
            .and_then(attestation_record)
            .filter(|record| {
                ["id", "session_id"].iter().all(|key| {
                    record[*key]
                        .as_str()
                        .is_some_and(|id| Uuid::parse_str(id).is_ok())
                })
            })
            .ok_or_else(|| {
                format!("attestations[{index}] is invalid: invalid attestation record")
            })?;
        history.push(record);
    }
    validate_history(task_id, &history).map_err(|error| error.to_string())?;
    Ok(history)
}
