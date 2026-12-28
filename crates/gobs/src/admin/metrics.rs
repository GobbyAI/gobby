//! `GET /api/metrics/current` and `GET /api/metrics/snapshots`: Python's metrics routes
//! (`routes/metrics.py`, `telemetry/instruments.py`).
//!
//! Neither body names a project or a session, so a confined caller reads what the
//! operator reads.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Response, StatusCode};
use chrono::{DateTime, Utc};
use gobby_core::domain_error::http::python;
use gobby_core::postgres_pool::Pool;
use gobby_core::telemetry::{SampleValue, Telemetry};
use serde_json::{Map, Value, json};

use super::query::{Checks, Filter, Pairs};
use super::{internal, reply};
use crate::MetricsOwner;

/// Overlay live registry entries on the newest Python snapshot while Python owns the writer.
pub(crate) async fn current(
    started: Instant,
    pool: Option<&Pool>,
    owner: MetricsOwner,
) -> Response<Body> {
    let mut live = collect_current_metrics(started);
    if owner == MetricsOwner::Python
        && let Some(pool) = pool
        && let Ok(Some(snapshot)) = tokio::time::timeout(Duration::from_secs(1), newest(pool)).await
    {
        for series in ["counters", "gauges", "histograms"] {
            if let (Some(live), Some(snapshot)) = (
                live.get_mut(series).and_then(Value::as_object_mut),
                snapshot.get(series).and_then(Value::as_object),
            ) {
                for (name, value) in snapshot {
                    live.entry(name.clone()).or_insert_with(|| value.clone());
                }
            }
        }
    }
    reply((StatusCode::OK, live))
}

async fn newest(pool: &Pool) -> Option<Value> {
    let client = pool.get().await.ok()?;
    let row = client
        .query_opt(
            "SELECT metrics_json FROM metric_snapshots ORDER BY timestamp DESC, id DESC LIMIT 1",
            &[],
        )
        .await
        .ok()??;
    row.try_get(0).ok()
}

/// Collect live process metrics in the shape shared by the current route and snapshots.
///
/// Series with the same metric name are summed. The payload uses empty `labels` and
/// histogram `buckets` objects, matching Python's current metrics shape.
pub fn collect_current_metrics(started: Instant) -> Value {
    let mut counters: BTreeMap<&str, u64> = BTreeMap::new();
    let mut gauges: BTreeMap<&str, f64> = BTreeMap::new();
    let mut histograms: BTreeMap<&str, (u64, f64)> = BTreeMap::new();
    for sample in Telemetry::global().snapshot() {
        match sample.value {
            SampleValue::Counter(value) => {
                let total = counters.entry(sample.name).or_default();
                *total = total.saturating_add(value);
            }
            SampleValue::Gauge(value) => *gauges.entry(sample.name).or_default() += value,
            SampleValue::Histogram { count, sum } => {
                let total = histograms.entry(sample.name).or_default();
                total.0 = total.0.saturating_add(count);
                total.1 += sum;
            }
        }
    }
    let counters: Map<String, Value> = counters
        .into_iter()
        .map(|(name, value)| (name.to_owned(), json!({"value": value, "labels": {}})))
        .collect();
    let gauges: Map<String, Value> = gauges
        .into_iter()
        .map(|(name, value)| (name.to_owned(), json!({"value": value, "labels": {}})))
        .collect();
    let histograms: Map<String, Value> = histograms
        .into_iter()
        .map(|(name, (count, sum))| {
            let body = json!({"count": count, "sum": sum, "buckets": {}, "labels": {}});
            (name.to_owned(), body)
        })
        .collect();
    json!({
        "counters": counters,
        "gauges": gauges,
        "histograms": histograms,
        "uptime_seconds": started.elapsed().as_secs_f64(),
    })
}

/// `GET /api/metrics/snapshots`: the stored snapshots of the last `hours`, oldest first.
pub(crate) async fn snapshots(pool: Option<&Pool>, pairs: &Pairs) -> Response<Body> {
    let mut checks = Checks::default();
    let hours = checks.int(pairs, "hours", Some(1), 1, 24).unwrap_or(1);
    let limit = checks
        .int(pairs, "limit", Some(120), 1, 1440)
        .unwrap_or(120);
    if let Some(refusal) = checks.refusal() {
        return refusal;
    }
    let Some(pool) = pool else {
        return unavailable();
    };
    let Ok(client) = pool.get().await else {
        return reply(python::hub_unavailable());
    };
    let mut filter = Filter::default();
    filter.newer_than("timestamp", hours, "hour");
    let limit = filter.bind(limit);
    let sql = format!(
        "SELECT timestamp, metrics_json FROM metric_snapshots WHERE TRUE{} \
         ORDER BY timestamp ASC LIMIT {limit}",
        filter.sql(),
    );
    let Ok(rows) = client.query(&sql, &filter.params()).await else {
        return internal();
    };
    let mut snapshots = Vec::with_capacity(rows.len());
    for row in &rows {
        let (Ok(at), Ok(metrics)) = (
            row.try_get::<_, DateTime<Utc>>(0),
            row.try_get::<_, Value>(1),
        ) else {
            return internal();
        };
        snapshots.push(json!({"timestamp": iso(at), "metrics": metrics}));
    }
    let count = snapshots.len();
    reply((
        StatusCode::OK,
        json!({"snapshots": snapshots, "count": count, "hours": hours}),
    ))
}

/// Python's 503 when the server holds no database.
pub(crate) fn unavailable() -> Response<Body> {
    reply((
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "Database not available"}),
    ))
}

/// Python's `datetime.isoformat()` for a UTC instant.
pub(crate) fn iso(at: DateTime<Utc>) -> String {
    let format = if at.timestamp_subsec_micros() == 0 {
        "%Y-%m-%dT%H:%M:%S+00:00"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f+00:00"
    };
    at.format(format).to_string()
}
