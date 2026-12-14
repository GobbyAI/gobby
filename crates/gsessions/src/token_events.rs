//! Session token-event reads, ported from Python's `TokenEventStore.list_session_events`
//! and `canonicalize_event_timestamp` (storage/token_events.py).

use chrono::{DateTime, NaiveTime, SubsecRound, TimeDelta, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::open_tool_errors::{iso_clock, iso_date, iso_offset};

/// An in-process request clock override for deterministic ingestion-time reads.
/// The HTTP client cannot set this extension.
#[derive(Clone, Copy)]
pub struct TokenEventClock(pub DateTime<Utc>);

/// One statement for every request: a null bound applies no `since` filter. Python's
/// row reader drops every value that is not a scalar, so the timestamps are never read
/// and `metadata` survives only as a JSON object. The session row is read in the same
/// snapshot as its events, so a session that leaves project `$4` takes its events with it:
/// no row means no such session, and one row of nulls a session with no matching event.
const SESSION_EVENTS: &str = "SELECT e.id, e.session_id::text, e.project_id::text, e.message_id,
    e.source, e.origin, e.model, e.model_family, e.input_tokens, e.output_tokens,
    e.cache_creation_tokens, e.cache_read_tokens, e.context_window,
    CASE WHEN jsonb_typeof(e.metadata) = 'object' THEN e.metadata END, e.api_calls
    FROM sessions s
    LEFT JOIN LATERAL (
        SELECT * FROM token_events t
        WHERE t.session_id = s.id AND ($2::timestamptz IS NULL OR t.event_at >= $2)
        ORDER BY t.event_at DESC, t.id DESC
        LIMIT $3
    ) e ON true
    WHERE s.id = $1 AND ($4::uuid IS NULL OR s.project_id = $4)
    ORDER BY e.event_at DESC, e.id DESC";

/// A session's newest `limit` events, newest first, at or after `since` when it is
/// nonempty. `now` stands in for a `since` that Python cannot parse. `None` when the
/// session is missing or, for a caller confined to `project`, belongs to another one.
pub async fn list_session_events(
    pool: &Pool,
    session_id: Uuid,
    project: Option<Uuid>,
    limit: i64,
    since: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<Vec<Value>>, DomainError> {
    // Python tests `if since:`, so only the empty string omits the bound.
    let bound = since
        .filter(|text| !text.is_empty())
        .map(|text| event_timestamp(text, now));
    let client = pool.get().await.map_err(DomainError::internal)?;
    let rows = client
        .query(SESSION_EVENTS, &[&session_id, &bound, &limit, &project])
        .await
        .map_err(DomainError::internal)?;
    if rows.is_empty() {
        return Ok(None);
    }
    rows.iter()
        .filter(|row| !matches!(row.try_get::<_, Option<i32>>(0), Ok(None)))
        .map(event)
        .collect::<Result<_, _>>()
        .map(Some)
        .map_err(DomainError::internal)
}

fn event(row: &Row) -> Result<Value, tokio_postgres::Error> {
    Ok(json!({
        "id": row.try_get::<_, i32>(0)?,
        "session_id": row.try_get::<_, String>(1)?,
        "project_id": row.try_get::<_, Option<String>>(2)?,
        "message_id": row.try_get::<_, Option<String>>(3)?,
        "source": row.try_get::<_, String>(4)?,
        "origin": row.try_get::<_, String>(5)?,
        "model": row.try_get::<_, Option<String>>(6)?,
        "model_family": row.try_get::<_, Option<String>>(7)?,
        "input_tokens": row.try_get::<_, i32>(8)?,
        "output_tokens": row.try_get::<_, i32>(9)?,
        "cache_creation_tokens": row.try_get::<_, i32>(10)?,
        "cache_read_tokens": row.try_get::<_, i32>(11)?,
        "context_window": row.try_get::<_, Option<i32>>(12)?,
        "event_at": null,
        "created_at": null,
        "metadata": row.try_get::<_, Option<Value>>(13)?,
        "api_calls": row.try_get::<_, Option<i32>>(14)?,
    }))
}

/// Python's `canonicalize_event_timestamp` for a nonempty string: `fromisoformat` after
/// every `Z` becomes `+00:00`, a naive value read as UTC, and the ingestion time where
/// Python raises, truncated to whole seconds.
pub(crate) fn event_timestamp(text: &str, now: DateTime<Utc>) -> DateTime<Utc> {
    fromisoformat(&text.replace('Z', "+00:00"))
        .unwrap_or(now)
        .trunc_subsecs(0)
}

/// A timestamp that names its time zone.
pub(crate) fn zoned_timestamp(text: &str) -> Option<DateTime<Utc>> {
    // The first ten characters may hold the date's own hyphens.
    text.get(10..)?.find(['Z', '+', '-'])?;
    fromisoformat(&text.replace('Z', "+00:00"))
}

/// The UTC instant `datetime.fromisoformat` names, a naive value taken as UTC.
pub(crate) fn fromisoformat(text: &str) -> Option<DateTime<Utc>> {
    let (date, suffix) = iso_date(text)?;
    let Some(separator) = suffix.chars().next() else {
        return Some(date.and_time(NaiveTime::MIN).and_utc());
    };
    // Python accepts any single Unicode code point as the date/time separator.
    let time = suffix.get(separator.len_utf8()..)?;
    let (clock, zone) = time.split_at(time.find(['+', '-']).unwrap_or(time.len()));
    let [hour, minute, second, micros] = iso_clock(clock)?;
    let local = if hour == 24 && minute == 0 && second == 0 && micros == 0 {
        // fromisoformat reads 24:00 as midnight of the next day.
        date.succ_opt()?.and_time(NaiveTime::MIN)
    } else {
        date.and_hms_micro_opt(hour, minute, second, micros)?
    };
    let offset = if zone.is_empty() {
        TimeDelta::zero()
    } else {
        iso_offset(zone)?
    };
    local
        .checked_sub_signed(offset)
        .map(|instant| instant.and_utc())
}
