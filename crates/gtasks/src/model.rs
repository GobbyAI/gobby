//! Existing PostgreSQL task rows and the two discovery projections.

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use tokio_postgres::{Error, Row, types::FromSqlOwned};
use uuid::Uuid;

pub type Fields = Map<String, Value>;

const BRIEF: &[&str] = &[
    "ref",
    "title",
    "state",
    "priority",
    "task_type",
    "parent_task_id",
    "created_at",
    "updated_at",
    "seq_num",
    "path_cache",
    "claimed_by_session_id",
    "category",
    "closed_at",
    "closed_in_session_id",
    "review_fail_count",
    "review_epoch",
    "merge_in_progress",
    "blocked_by_merge",
    "escalated_at",
    "is_escalated",
    "start_date",
    "due_date",
    "assigned_agent",
    "implementation_domain",
    "additional_skills",
    "id",
];

/// The key order of `Task.to_dict` (`storage/tasks/_models.py:364-411`).
const FULL: &[&str] = &[
    "ref",
    "project_id",
    "title",
    "state",
    "priority",
    "task_type",
    "created_at",
    "updated_at",
    "description",
    "parent_task_id",
    "created_in_session_id",
    "claimed_by_session_id",
    "delegated_to_session_id",
    "delegated_by_session_id",
    "delegation_reason",
    "delegated_at",
    "closed_in_session_id",
    "closed_commit_sha",
    "closed_at",
    "labels",
    "closed_reason",
    "review_status",
    "review_feedback",
    "category",
    "validation_criteria",
    "review_fail_count",
    "review_epoch",
    "validation_override_reason",
    "merge_in_progress",
    "blocked_by_merge",
    "commits",
    "escalated_at",
    "escalation_reason",
    "is_escalated",
    "seq_num",
    "path_cache",
    "start_date",
    "due_date",
    "assigned_agent",
    "implementation_domain",
    "additional_skills",
    "id",
];

/// The named fields, in the order of `keys`.
fn ordered(fields: &Fields, keys: &[&str]) -> Fields {
    keys.iter()
        .map(|key| ((*key).to_owned(), fields[*key].clone()))
        .collect()
}

pub fn task_projections(row: &Row) -> Result<(Value, Value), Error> {
    let fields = task_fields(row)?;
    let brief = ordered(&fields, BRIEF);
    Ok((Value::Object(fields), Value::Object(brief)))
}

fn task_fields(row: &Row) -> Result<Fields, Error> {
    let id = row.try_get::<_, Uuid>("id")?.to_string();
    let sequence = optional::<i32>(row, "seq_num")?;
    let reference = match sequence {
        Some(seq) if seq != 0 => format!("#{seq}"),
        _ => id[..8].to_owned(),
    };
    let mut fields = Fields::new();
    fields.insert("id".into(), json!(id));
    fields.insert("ref".into(), json!(reference));
    fields.insert("seq_num".into(), json!(sequence));
    fields.insert(
        "priority".into(),
        json!(optional::<i32>(row, "priority")?.unwrap_or(999)),
    );
    for key in [
        "project_id",
        "parent_task_id",
        "created_in_session_id",
        "claimed_by_session_id",
        "delegated_to_session_id",
        "delegated_by_session_id",
        "closed_in_session_id",
    ] {
        fields.insert(
            key.into(),
            json!(optional::<Uuid>(row, key)?.map(|id| id.to_string())),
        );
    }
    for key in [
        "title",
        "task_type",
        "description",
        "delegation_reason",
        "closed_commit_sha",
        "closed_reason",
        "review_feedback",
        "category",
        "validation_criteria",
        "validation_override_reason",
        "escalation_reason",
        "path_cache",
        "assigned_agent",
        "implementation_domain",
    ] {
        fields.insert(key.into(), json!(optional::<String>(row, key)?));
    }
    for key in [
        "created_at",
        "updated_at",
        "delegated_at",
        "closed_at",
        "escalated_at",
    ] {
        fields.insert(key.into(), timestamp(row, key)?);
    }
    for key in ["start_date", "due_date"] {
        fields.insert(
            key.into(),
            json!(optional::<NaiveDate>(row, key)?.map(|date| date.to_string())),
        );
    }
    for key in ["merge_in_progress", "blocked_by_merge", "is_escalated"] {
        fields.insert(
            key.into(),
            json!(optional::<bool>(row, key)?.unwrap_or_default()),
        );
    }
    for key in ["commits", "additional_skills"] {
        fields.insert(key.into(), optional(row, key)?.unwrap_or(Value::Null));
    }
    fields.insert(
        "labels".into(),
        optional(row, "labels")?.unwrap_or_else(|| json!([])),
    );
    fields.insert(
        "review_status".into(),
        default_if_absent::<String>(row, "review_status", json!("pending"))?,
    );
    fields.insert(
        "review_fail_count".into(),
        default_if_absent::<i32>(row, "review_fail_count", json!(0))?,
    );
    fields.insert(
        "review_epoch".into(),
        default_if_absent::<i32>(row, "review_epoch", json!(1))?,
    );
    fields.insert("state".into(), task_state(row, &fields)?);
    Ok(ordered(&fields, FULL))
}

fn default_if_absent<T: FromSqlOwned + serde::Serialize>(
    row: &Row,
    column: &str,
    default: Value,
) -> Result<Value, Error> {
    if row.columns().iter().any(|field| field.name() == column) {
        return Ok(json!(row.try_get::<_, Option<T>>(column)?));
    }
    Ok(default)
}

pub(crate) fn optional<T: FromSqlOwned>(row: &Row, column: &str) -> Result<Option<T>, Error> {
    if row.columns().iter().any(|field| field.name() == column) {
        return row.try_get(column);
    }
    Ok(None)
}

pub(crate) fn timestamp(row: &Row, key: &str) -> Result<Value, Error> {
    Ok(json!(optional::<DateTime<Utc>>(row, key)?.map(isoformat)))
}

/// Python's `datetime.isoformat()` for a stored timestamp: whole seconds drop
/// the fraction, anything else keeps microseconds.
pub(crate) fn isoformat(time: DateTime<Utc>) -> String {
    use chrono::Timelike;
    let precision = if time.nanosecond() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, false)
}

/// Pydantic's JSON form of a stored datetime string, as `TaskAttestation.created_at`
/// renders it (`tasks/attestations.py:81`): microseconds only when nonzero (finer digits
/// truncated), `Z` for a zero offset, any other offset as `+HH:MM`, a naive time bare.
/// `None` for text outside RFC 3339 and naive `T`/space forms, which callers keep verbatim.
pub(crate) fn pydantic_datetime(text: &str) -> Option<String> {
    use chrono::{NaiveDateTime, Timelike};
    let (time, offset) = match DateTime::parse_from_rfc3339(text) {
        Ok(time) => (time.naive_local(), Some(time.offset().local_minus_utc())),
        Err(_) => (
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
                .iter()
                .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())?,
            None,
        ),
    };
    // chrono admits a leap second as `:60`, which pydantic refuses.
    if time.nanosecond() >= 1_000_000_000 {
        return None;
    }
    let mut rendered = time.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = time.nanosecond() / 1_000;
    if micros != 0 {
        rendered.push_str(&format!(".{micros:06}"));
    }
    match offset {
        Some(0) => rendered.push('Z'),
        Some(seconds) => {
            let sign = if seconds < 0 { '-' } else { '+' };
            let minutes = seconds.unsigned_abs() / 60;
            rendered.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
        }
        None => {}
    }
    Some(rendered)
}

fn task_state(row: &Row, fields: &Fields) -> Result<Value, Error> {
    let hold = optional::<String>(row, "hold_state")?;
    let hold = hold
        .as_deref()
        .filter(|hold| matches!(*hold, "needs_human" | "deferred"))
        .or_else(|| {
            fields["labels"]
                .as_array()
                .is_some_and(|values| values.iter().any(|label| label == "awaiting-human-review"))
                .then_some("needs_human")
        });
    let is_closed = !fields["closed_at"].is_null();
    let is_escalated = fields["is_escalated"] == true || !fields["escalated_at"].is_null();
    let is_claimed = !fields["claimed_by_session_id"].is_null();
    let projected = optional::<String>(row, "projected_state")?;
    let name = if is_closed {
        "closed"
    } else if is_escalated {
        "escalated"
    } else if let Some(hold) = hold {
        hold
    } else if projected.as_deref() == Some("blocked") || fields["blocked_by_merge"] == true {
        "blocked"
    } else if is_claimed {
        "in_progress"
    } else {
        "open"
    };
    Ok(json!({
        "name": name,
        "hold_state": hold,
        "follow_up_at": timestamp(row, "follow_up_at")?,
        "owner_session_id": fields["claimed_by_session_id"],
        "is_claimed": is_claimed,
        "is_closed": is_closed,
        "is_escalated": is_escalated,
        "is_blocked": name == "blocked",
        "closed_at": fields["closed_at"],
        "closed_reason": fields["closed_reason"],
        "closed_in_session_id": fields["closed_in_session_id"],
        "closed_commit_sha": fields["closed_commit_sha"],
        "escalated_at": fields["escalated_at"],
        "escalation_reason": fields["escalation_reason"],
        "assigned_agent": fields["assigned_agent"],
        "implementation_domain": fields["implementation_domain"],
        "additional_skills": fields["additional_skills"],
    }))
}

#[cfg(test)]
mod tests {
    use super::pydantic_datetime;

    #[test]
    fn pydantic_datetime_matches_pydantic_rendering() {
        for (stored, rendered) in [
            ("2026-01-01T00:00:00+00:00", "2026-01-01T00:00:00Z"),
            ("2026-01-01T00:00:00-00:00", "2026-01-01T00:00:00Z"),
            ("2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z"),
            ("2026-01-01T00:00:00.5+00:00", "2026-01-01T00:00:00.500000Z"),
            (
                "2026-01-01 00:00:00.123456789Z",
                "2026-01-01T00:00:00.123456Z",
            ),
            (
                "2026-01-01T05:00:00.25+05:00",
                "2026-01-01T05:00:00.250000+05:00",
            ),
            ("2026-01-01T00:00:00-03:30", "2026-01-01T00:00:00-03:30"),
            ("2026-01-01T00:00:00", "2026-01-01T00:00:00"),
            ("2026-01-01 00:00:00.5", "2026-01-01T00:00:00.500000"),
        ] {
            assert_eq!(
                pydantic_datetime(stored).as_deref(),
                Some(rendered),
                "{stored}"
            );
        }
    }

    #[test]
    fn pydantic_datetime_leaves_unsupported_text_alone() {
        for stored in ["not a time", "2026-01-01T23:59:60Z", ""] {
            assert_eq!(pydantic_datetime(stored), None, "{stored}");
        }
    }
}
