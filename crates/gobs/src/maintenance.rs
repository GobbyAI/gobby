//! Isolated observability retention and snapshot iterations.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio_postgres::{Client, Error};

pub const TOOL_CLEANUP_INTERVAL: Duration = Duration::from_secs(86_400);
pub const TOOL_ARCHIVE_INTERVAL: Duration = Duration::from_secs(86_400);
pub const TOOL_STARTUP_WINDOW: Duration = Duration::from_secs(300);
pub const TOOL_CLEANUP_STARTUP_DELAY: Duration = Duration::from_secs(24);
pub const TOOL_ARCHIVE_STARTUP_DELAY: Duration = Duration::from_secs(165);
pub const SPAN_CLEANUP_INTERVAL: Duration = Duration::from_secs(86_400);
pub const OBSERVATION_CLEANUP_INTERVAL: Duration = Duration::from_secs(86_400);
pub const METRIC_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(60);

pub const TOOL_CLEANUP_RETENTION_DAYS: i32 = 7;
pub const TOOL_ARCHIVE_RETENTION_DAYS: i32 = 30;
pub const SPAN_RETENTION_DAYS: i32 = 7;
pub const OBSERVATION_RETENTION_DAYS: i32 = 30;
pub const METRIC_SNAPSHOT_RETENTION_HOURS: i32 = 24;
pub const METRIC_SNAPSHOT_CLEANUP_BATCH: i64 = 1_000;

#[derive(Debug)]
pub enum IterationError {
    InvalidToolRetention,
    CutoffOutOfRange,
    Database(Error),
}

impl From<Error> for IterationError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

/// Saving and trimming run separately so each effect has its own result.
#[derive(Debug)]
pub struct SnapshotOutcome {
    pub save: Result<(), Error>,
    pub trim: Result<u64, IterationError>,
}

pub async fn cleanup_tool_metrics(
    _client: &Client,
    _now: DateTime<Utc>,
    _retention_days: i32,
) -> Result<u64, IterationError> {
    Ok(0)
}

pub async fn archive_tool_events(
    _client: &Client,
    _now: DateTime<Utc>,
    _retention_days: i32,
) -> Result<u64, IterationError> {
    Ok(0)
}

pub async fn cleanup_spans(
    _client: &Client,
    _now: DateTime<Utc>,
    _retention_days: i32,
) -> Result<u64, IterationError> {
    Ok(0)
}

pub async fn cleanup_observations(
    _client: &mut Client,
    _now: DateTime<Utc>,
    _retention_days: i32,
) -> Result<u64, IterationError> {
    Ok(0)
}

pub async fn snapshot_metrics(
    _client: &Client,
    _now: DateTime<Utc>,
    _retention_hours: i32,
    _payload: &Value,
) -> SnapshotOutcome {
    SnapshotOutcome {
        save: Ok(()),
        trim: Ok(0),
    }
}
