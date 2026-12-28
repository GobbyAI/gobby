//! Isolated observation storage and its privacy boundary.

mod sample;

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Value, json};
use tokio_postgres::Client;

use crate::authority::admit;

pub use sample::RedactedSample;

pub const COUNT_SEMANTICS: &str = "retention-window distinct transcript occurrences; hourly last-seen display/sort precision with matching pruning grace";

pub struct ObservationInput {
    pub session_id: Option<String>,
    pub source: String,
    pub kind: String,
    pub name: String,
    pub server_name: String,
    pub tool_type: String,
    pub source_ref: String,
    pub source_line: Option<i32>,
    pub sample: RedactedSample,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ObservationRow {
    pub source: String,
    pub kind: String,
    pub name: String,
    pub server_name: String,
    pub tool_type: String,
    pub count: i64,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub example_session_id: Option<String>,
    pub sample_keys: Vec<String>,
    pub sample_hash: String,
}

#[derive(Debug)]
pub enum ObservationError {
    /// Holds `TransactionError::Stale` when the daemon lease was lost; nothing was written.
    Database(TransactionError),
    /// A batch named a session id that is not a UUID; nothing was written.
    InvalidSessionId,
}

impl From<TransactionError> for ObservationError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl From<tokio_postgres::Error> for ObservationError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error.into())
    }
}

/// Record one occurrence; true only when the aggregate count incremented.
/// An observation without a stable `source_ref` is not stored.
pub async fn record(
    pool: &Pool,
    now: DateTime<Utc>,
    observation: &ObservationInput,
) -> Result<bool, ObservationError> {
    if observation.source_ref.is_empty() {
        return Ok(false);
    }
    let keys = Value::from(observation.sample.keys().to_vec());
    let hash = observation.sample.hash();
    let session_id = observation.session_id.as_deref();
    admit(pool)?;
    pool.fenced_transaction(None, async |transaction| {
        let inserted = transaction
            .query_opt(
                "INSERT INTO unmodeled_observation_events (
                id, session_id, source, kind, name, server_name, tool_type, source_ref,
                source_line, sample_keys, sample_hash, first_seen_at, last_seen_at
             )
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                     $11, $11)
             ON CONFLICT (session_id, source, kind, name, server_name, tool_type, source_ref,
                          sample_hash) DO NOTHING
             RETURNING id",
                &[
                    &session_id,
                    &observation.source,
                    &observation.kind,
                    &observation.name,
                    &observation.server_name,
                    &observation.tool_type,
                    &observation.source_ref,
                    &observation.source_line,
                    &keys,
                    &hash,
                    &now,
                ],
            )
            .await?;
        if inserted.is_some() {
            transaction
                .execute(
                    "INSERT INTO unmodeled_observations (
                    source, kind, name, server_name, tool_type, count, first_seen_at,
                    last_seen_at, example_session_id, sample_keys, sample_hash
                 )
                 VALUES ($1, $2, $3, $4, $5, 1, $6, $6, $7::text::uuid, $8, $9)
                 ON CONFLICT (source, kind, name, server_name, tool_type) DO UPDATE SET
                    count = unmodeled_observations.count + 1,
                    last_seen_at = EXCLUDED.last_seen_at,
                    example_session_id = EXCLUDED.example_session_id,
                    sample_keys = EXCLUDED.sample_keys,
                    sample_hash = EXCLUDED.sample_hash",
                    &[
                        &observation.source,
                        &observation.kind,
                        &observation.name,
                        &observation.server_name,
                        &observation.tool_type,
                        &now,
                        &session_id,
                        &keys,
                        &hash,
                    ],
                )
                .await?;
            return Ok(true);
        }
        // Separate predicates keep the NULL session on the dedup index.
        let event_refresh = if session_id.is_some() {
            "UPDATE unmodeled_observation_events SET last_seen_at = $1::timestamptz
         WHERE session_id = $8::text::uuid
           AND last_seen_at < $1::timestamptz - INTERVAL '3600 seconds'
           AND source = $2 AND kind = $3 AND name = $4 AND server_name = $5
           AND tool_type = $6 AND source_ref = $7 AND sample_hash = $9"
        } else {
            "UPDATE unmodeled_observation_events SET last_seen_at = $1::timestamptz
         WHERE session_id IS NULL AND $8::text IS NULL
           AND last_seen_at < $1::timestamptz - INTERVAL '3600 seconds'
           AND source = $2 AND kind = $3 AND name = $4 AND server_name = $5
           AND tool_type = $6 AND source_ref = $7 AND sample_hash = $9"
        };
        transaction
            .execute(
                event_refresh,
                &[
                    &now,
                    &observation.source,
                    &observation.kind,
                    &observation.name,
                    &observation.server_name,
                    &observation.tool_type,
                    &observation.source_ref,
                    &session_id,
                    &hash,
                ],
            )
            .await?;
        transaction
            .execute(
                "UPDATE unmodeled_observations SET last_seen_at = $1::timestamptz
             WHERE last_seen_at < $1::timestamptz - INTERVAL '3600 seconds'
               AND source = $2 AND kind = $3 AND name = $4 AND server_name = $5
               AND tool_type = $6",
                &[
                    &now,
                    &observation.source,
                    &observation.kind,
                    &observation.name,
                    &observation.server_name,
                    &observation.tool_type,
                ],
            )
            .await?;
        Ok(false)
    })
    .await
}

/// The distinct-occurrence identity, in Python's sort order.
type Identity = [String; 8];
/// The aggregate key: source, kind, name, server name, tool type.
type AggregateKey = [String; 5];

struct Event<'a> {
    session_id: Option<String>,
    observation: &'a ObservationInput,
}

impl Event<'_> {
    fn aggregate_key(&self) -> AggregateKey {
        let observation = self.observation;
        [
            observation.source.clone(),
            observation.kind.clone(),
            observation.name.clone(),
            observation.server_name.clone(),
            observation.tool_type.clone(),
        ]
    }

    fn identity(&self) -> Identity {
        let [source, kind, name, server_name, tool_type] = self.aggregate_key();
        [
            source,
            kind,
            name,
            server_name,
            tool_type,
            self.session_id.clone().unwrap_or_default(),
            self.observation.source_ref.clone(),
            self.observation.sample.hash().to_owned(),
        ]
    }

    fn payload(&self) -> Value {
        let observation = self.observation;
        json!({
            "session_id": self.session_id,
            "source": observation.source,
            "kind": observation.kind,
            "name": observation.name,
            "server_name": observation.server_name,
            "tool_type": observation.tool_type,
            "source_ref": observation.source_ref,
            "source_line": observation.source_line,
            "sample_keys": observation.sample.keys(),
            "sample_hash": observation.sample.hash(),
        })
    }
}

/// Persist one rendered window in three statements and one transaction, with
/// the same distinct-occurrence and last-seen semantics as [`record`].
/// Returns the number of newly stored occurrences.
pub async fn record_many(
    pool: &Pool,
    now: DateTime<Utc>,
    observations: &[ObservationInput],
) -> Result<u64, ObservationError> {
    // Later duplicates replace earlier ones; first-seen order is kept.
    let mut events: Vec<(Identity, Event<'_>)> = Vec::new();
    let mut positions: HashMap<Identity, usize> = HashMap::new();
    for observation in observations {
        if observation.source_ref.is_empty() {
            continue;
        }
        let session_id = match observation.session_id.as_deref() {
            None | Some("") => None,
            Some(text) => Some(
                uuid::Uuid::parse_str(text)
                    .map_err(|_| ObservationError::InvalidSessionId)?
                    .hyphenated()
                    .to_string(),
            ),
        };
        let event = Event {
            session_id,
            observation,
        };
        let identity = event.identity();
        match positions.get(&identity) {
            Some(&position) => events[position].1 = event,
            None => {
                positions.insert(identity.clone(), events.len());
                events.push((identity, event));
            }
        }
    }
    if events.is_empty() {
        return Ok(0);
    }
    // Consistent lock order also lets overlapping concurrent batches compose.
    let mut ordered: Vec<&(Identity, Event<'_>)> = events.iter().collect();
    ordered.sort_by(|left, right| left.0.cmp(&right.0));
    let payload = Value::Array(ordered.iter().map(|(_, event)| event.payload()).collect());

    admit(pool)?;
    pool.fenced_transaction(None, async |transaction| {
        let inserted = transaction
            .query(
                "INSERT INTO unmodeled_observation_events (
                id, session_id, source, kind, name, server_name, tool_type, source_ref,
                source_line, sample_keys, sample_hash, first_seen_at, last_seen_at
             )
             SELECT gen_random_uuid(), session_id, source, kind, name, server_name, tool_type,
                    source_ref, source_line, sample_keys, sample_hash, $2::timestamptz,
                    $2::timestamptz
             FROM jsonb_to_recordset($1::jsonb) AS x(
                session_id uuid, source text, kind text, name text, server_name text,
                tool_type text, source_ref text, source_line integer, sample_keys jsonb,
                sample_hash text
             )
             ON CONFLICT (session_id, source, kind, name, server_name, tool_type, source_ref,
                          sample_hash) DO NOTHING
             RETURNING source, kind, name, server_name, tool_type, session_id::text,
                       source_ref, sample_hash",
                &[&payload, &now],
            )
            .await?;
        transaction
            .execute(
                "WITH incoming AS (
                SELECT * FROM jsonb_to_recordset($1::jsonb) AS x(
                    session_id uuid, source text, kind text, name text, server_name text,
                    tool_type text, source_ref text, sample_hash text
                )
             ), refreshed_sessions AS (
                UPDATE unmodeled_observation_events AS event SET last_seen_at = $2::timestamptz
                FROM incoming AS x
                WHERE event.session_id = x.session_id
                  AND event.last_seen_at < $2::timestamptz - INTERVAL '3600 seconds'
                  AND event.source = x.source AND event.kind = x.kind AND event.name = x.name
                  AND event.server_name = x.server_name AND event.tool_type = x.tool_type
                  AND event.source_ref = x.source_ref AND event.sample_hash = x.sample_hash
             )
             UPDATE unmodeled_observation_events AS event SET last_seen_at = $2::timestamptz
             FROM incoming AS x
             WHERE event.session_id IS NULL AND x.session_id IS NULL
               AND event.last_seen_at < $2::timestamptz - INTERVAL '3600 seconds'
               AND event.source = x.source AND event.kind = x.kind AND event.name = x.name
               AND event.server_name = x.server_name AND event.tool_type = x.tool_type
               AND event.source_ref = x.source_ref AND event.sample_hash = x.sample_hash",
                &[&payload, &now],
            )
            .await?;

        let mut counts: HashMap<AggregateKey, i64> = HashMap::new();
        let mut novel: HashSet<Identity> = HashSet::new();
        for row in &inserted {
            let key: AggregateKey = [
                row.try_get(0)?,
                row.try_get(1)?,
                row.try_get(2)?,
                row.try_get(3)?,
                row.try_get(4)?,
            ];
            let session_id: Option<String> = row.try_get(5)?;
            *counts.entry(key.clone()).or_default() += 1;
            let [source, kind, name, server_name, tool_type] = key;
            novel.insert([
                source,
                kind,
                name,
                server_name,
                tool_type,
                session_id.unwrap_or_default(),
                row.try_get(6)?,
                row.try_get(7)?,
            ]);
        }
        // The last novel occurrence names each aggregate's example; with none,
        // the first occurrence only refreshes last-seen.
        let mut aggregates: HashMap<AggregateKey, &Event<'_>> = HashMap::new();
        for (identity, event) in &events {
            let key = event.aggregate_key();
            if novel.contains(identity) || !aggregates.contains_key(&key) {
                aggregates.insert(key, event);
            }
        }
        let mut aggregates: Vec<(AggregateKey, &Event<'_>)> = aggregates.into_iter().collect();
        aggregates.sort_by(|left, right| left.0.cmp(&right.0));
        let aggregate_payload = Value::Array(
            aggregates
                .iter()
                .map(|(key, event)| {
                    let mut row = event.payload();
                    row["count"] = Value::from(counts.get(key).copied().unwrap_or(0));
                    row
                })
                .collect(),
        );
        transaction
            .execute(
                "WITH incoming AS (
                SELECT * FROM jsonb_to_recordset($1::jsonb) AS x(
                    source text, kind text, name text, server_name text, tool_type text,
                    count bigint, session_id uuid, sample_keys jsonb, sample_hash text
                )
             ), refreshed AS (
                UPDATE unmodeled_observations AS aggregate SET last_seen_at = $2::timestamptz
                FROM incoming AS x
                WHERE x.count = 0
                  AND aggregate.last_seen_at < $2::timestamptz - INTERVAL '3600 seconds'
                  AND aggregate.source = x.source AND aggregate.kind = x.kind
                  AND aggregate.name = x.name AND aggregate.server_name = x.server_name
                  AND aggregate.tool_type = x.tool_type
             )
             INSERT INTO unmodeled_observations (
                source, kind, name, server_name, tool_type, count, first_seen_at,
                last_seen_at, example_session_id, sample_keys, sample_hash
             )
             SELECT source, kind, name, server_name, tool_type, count, $2::timestamptz,
                    $2::timestamptz, session_id, sample_keys, sample_hash
             FROM incoming WHERE count > 0
             ON CONFLICT (source, kind, name, server_name, tool_type) DO UPDATE SET
                count = unmodeled_observations.count + EXCLUDED.count,
                last_seen_at = EXCLUDED.last_seen_at,
                example_session_id = CASE WHEN EXCLUDED.count > 0
                    THEN EXCLUDED.example_session_id
                    ELSE unmodeled_observations.example_session_id END,
                sample_keys = CASE WHEN EXCLUDED.count > 0
                    THEN EXCLUDED.sample_keys ELSE unmodeled_observations.sample_keys END,
                sample_hash = CASE WHEN EXCLUDED.count > 0
                    THEN EXCLUDED.sample_hash ELSE unmodeled_observations.sample_hash END",
                &[&aggregate_payload, &now],
            )
            .await?;
        Ok(inserted.len() as u64)
    })
    .await
}

/// Aggregate rows sorted as a discovery worklist. An empty filter matches
/// everything; the limit is clamped to 1..=500.
pub async fn list_observations(
    client: &Client,
    source: Option<&str>,
    kind: Option<&str>,
    limit: i32,
) -> Result<Vec<ObservationRow>, ObservationError> {
    let source = source.filter(|value| !value.is_empty());
    let kind = kind.filter(|value| !value.is_empty());
    let limit = i64::from(limit.clamp(1, 500));
    let mut clauses = Vec::new();
    let mut parameters: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
    if let Some(source) = &source {
        parameters.push(source);
        clauses.push(format!("source = ${}", parameters.len()));
    }
    if let Some(kind) = &kind {
        parameters.push(kind);
        clauses.push(format!("kind = ${}", parameters.len()));
    }
    parameters.push(&limit);
    let filter = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let rows = client
        .query(
            &format!(
                "SELECT source, kind, name, server_name, tool_type, count, first_seen_at,
                        last_seen_at, example_session_id::text, sample_keys, sample_hash
                 FROM unmodeled_observations
                 {filter}
                 ORDER BY count DESC, last_seen_at DESC, source ASC, kind ASC, name ASC
                 LIMIT ${}",
                parameters.len()
            ),
            &parameters,
        )
        .await?;
    rows.iter()
        .map(|row| {
            let sample_keys = decode_sample_keys(row.try_get(9)?);
            Ok(ObservationRow {
                source: row.try_get(0)?,
                kind: row.try_get(1)?,
                name: row.try_get(2)?,
                server_name: row.try_get(3)?,
                tool_type: row.try_get(4)?,
                count: row.try_get(5)?,
                first_seen_at: row.try_get(6)?,
                last_seen_at: row.try_get(7)?,
                example_session_id: row.try_get(8)?,
                sample_keys,
                sample_hash: row.try_get(10)?,
            })
        })
        .collect()
}

/// Python's `_row_from_db` key decode. A JSON string holding encoded JSON is
/// decoded first; an array yields its elements, and iterating a decoded
/// object or string yields its keys or characters, as Python's loop does.
/// Anything else, or text that does not decode, yields no keys.
fn decode_sample_keys(stored: Value) -> Vec<String> {
    match stored {
        Value::Array(keys) => keys.iter().map(python_str).collect(),
        Value::String(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(keys)) => keys.iter().map(python_str).collect(),
            Ok(Value::Object(map)) => map.keys().cloned().collect(),
            Ok(Value::String(text)) => text.chars().map(String::from).collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Python's `str()` of a decoded JSON scalar; containers keep JSON spelling.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

#[cfg(test)]
#[path = "observations/tests.rs"]
mod tests;
