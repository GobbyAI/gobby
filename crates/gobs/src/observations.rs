//! Isolated observation storage and its privacy boundary.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use tokio_postgres::Client;

pub const COUNT_SEMANTICS: &str = "retention-window distinct transcript occurrences; hourly last-seen display/sort precision with matching pruning grace";

pub struct RedactedSample {
    keys: Vec<String>,
    hash: String,
    redacted: Value,
}

impl RedactedSample {
    pub fn from_json(_raw: &Map<String, Value>) -> Self {
        Self {
            keys: Vec::new(),
            hash: String::new(),
            redacted: Value::Null,
        }
    }

    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }

    pub fn redacted(&self) -> &Value {
        &self.redacted
    }
}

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
    Database(tokio_postgres::Error),
}

impl From<tokio_postgres::Error> for ObservationError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

pub async fn record(
    _client: &mut Client,
    _now: DateTime<Utc>,
    _observation: &ObservationInput,
) -> Result<bool, ObservationError> {
    Ok(false)
}

pub async fn record_many(
    _client: &mut Client,
    _now: DateTime<Utc>,
    _observations: &[ObservationInput],
) -> Result<u64, ObservationError> {
    Ok(0)
}

pub async fn list_observations(
    _client: &Client,
    _source: Option<&str>,
    _kind: Option<&str>,
    _limit: i32,
) -> Result<Vec<ObservationRow>, ObservationError> {
    Ok(Vec::new())
}
