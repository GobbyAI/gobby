//! Synchronous quota detection for raw transcript records.

use chrono::{DateTime, Datelike, TimeDelta, Utc};
use serde_json::{Map, Value};

use super::QuotaObservation;

/// A quota record and its position in the session transcript.
pub struct TranscriptQuotaSignal<'a> {
    pub record: &'a Map<String, Value>,
    pub observed_at: DateTime<Utc>,
    pub cursor: u64,
}

/// Folds the quota records from one session pass into one observation.
pub fn fold_transcript_quota(
    _provider: &str,
    _source_key: &str,
    _signals: &[TranscriptQuotaSignal<'_>],
) -> Option<QuotaObservation> {
    None
}

/// Reports whether a transcript record contains a quota reading for the provider.
pub fn reads_quota(
    provider: &str,
    record: &Map<String, Value>,
    observed_at: DateTime<Utc>,
) -> bool {
    match provider {
        "codex" => reads_codex(record),
        "agy" => agy_reset(record, observed_at).is_some(),
        _ => false,
    }
}

fn reads_codex(record: &Map<String, Value>) -> bool {
    if record.get("type").and_then(Value::as_str) != Some("event_msg") {
        return false;
    }
    let Some(payload) = record.get("payload").and_then(Value::as_object) else {
        return false;
    };
    match payload.get("type").and_then(Value::as_str) {
        Some("token_count") => payload
            .get("rate_limits")
            .and_then(Value::as_object)
            .is_some_and(reads_codex_rate_limits),
        Some("task_complete") => {
            payload
                .get("error")
                .and_then(Value::as_object)
                .and_then(|error| error.get("codex_error_info"))
                .and_then(Value::as_str)
                == Some("usage_limit_exceeded")
        }
        _ => false,
    }
}

fn reads_codex_rate_limits(limits: &Map<String, Value>) -> bool {
    let limit_id = limits.get("limit_id").filter(|value| !value.is_null());
    if limit_id.is_some_and(|value| !value.as_str().is_some_and(|id| !id.is_empty())) {
        return false;
    }

    let reached_field = limits.get("rate_limit_reached_type");
    let reached = reached_field.filter(|value| !value.is_null());
    if reached.is_some_and(|value| {
        !matches!(
            value.as_str(),
            Some(
                "rate_limit_reached"
                    | "workspace_owner_credits_depleted"
                    | "workspace_member_credits_depleted"
                    | "workspace_owner_usage_limit_reached"
                    | "workspace_member_usage_limit_reached"
            )
        )
    }) {
        return false;
    }
    let spend_control = limits.get("spend_control_reached");
    if spend_control.is_some_and(|value| !value.is_null() && !value.is_boolean()) {
        return false;
    }

    let mut previous_minutes = None;
    for name in ["primary", "secondary"] {
        let Some(window) = limits.get(name).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(minutes) = window_minutes(window) else {
            return false;
        };
        if previous_minutes.replace(minutes) == Some(minutes) {
            return false;
        }
    }

    let spend_control = spend_control.and_then(Value::as_bool);
    previous_minutes.is_some()
        || reached.is_some()
        || spend_control == Some(true)
        || (reached_field.is_some_and(Value::is_null) && spend_control == Some(false))
}

fn window_minutes(window: &Value) -> Option<i32> {
    let window = window.as_object()?;
    let used = window.get("used_percent")?.as_f64()?;
    let minutes = i32::try_from(window.get("window_minutes")?.as_i64()?).ok()?;
    ((0.0..=100.0).contains(&used) && minutes > 0).then_some(minutes)
}

fn agy_reset(record: &Map<String, Value>, observed_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if record.get("status").and_then(Value::as_str) != Some("ERROR") {
        return None;
    }
    let message = record
        .get("error")?
        .as_str()?
        .strip_prefix("Individual quota reached.")?;
    let mut duration = message
        .split("Resets in ")
        .skip(1)
        .find(|suffix| duration_part(suffix).is_some())?;
    let mut seconds = 0_i64;
    while let Some((digits, scale, rest)) = duration_part(duration) {
        let amount: i64 = digits.parse().ok()?;
        seconds = seconds.checked_add(amount.checked_mul(scale)?)?;
        duration = rest;
    }
    if seconds == 0 {
        return None;
    }
    let reset = observed_at.checked_add_signed(TimeDelta::try_seconds(seconds)?)?;
    (1..=9999).contains(&reset.year()).then_some(reset)
}

fn duration_part(input: &str) -> Option<(&str, i64, &str)> {
    let digits = input.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let scale = match *input.as_bytes().get(digits)? {
        b'h' => 3600,
        b'm' => 60,
        b's' => 1,
        _ => return None,
    };
    Some((&input[..digits], scale, &input[digits + 1..]))
}
