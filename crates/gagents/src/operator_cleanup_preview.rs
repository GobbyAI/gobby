//! Read-only counts and samples for the operator's agent cleanup preview.

use axum::body::Body;
use axum::http::{Response, StatusCode};
use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::run_list_route::respond;

pub(crate) async fn cleanup_preview(pool: &Pool, query: Option<&str>) -> Response<Body> {
    let timeout_minutes = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(name, _)| name == "timeout_minutes")
        .map_or(Ok(30), |(_, value)| value.parse::<i32>());
    let Ok(timeout_minutes) = timeout_minutes else {
        return respond(http::parts(&DomainError::new(
            DomainErrorClass::Validation,
            "timeout_minutes must be a signed 32-bit integer",
        )));
    };

    // These match the CLI dry run's age predicates. Both counts and samples use one snapshot.
    let preview = pool
        .read_snapshot(async |tx| {
            let running = tx
                .query(
                    "SELECT id, started_at, count(*) OVER () FROM agent_runs
                     WHERE status = 'running' AND started_at < now() - make_interval(mins => $1)
                     ORDER BY started_at, id LIMIT 5",
                    &[&timeout_minutes],
                )
                .await?;
            let pending = tx
                .query(
                    "SELECT id, created_at, count(*) OVER () FROM agent_runs
                     WHERE status = 'pending' AND created_at < now() - interval '60 minutes'
                     ORDER BY created_at, id LIMIT 5",
                    &[],
                )
                .await?;
            Ok::<_, TransactionError>((running, pending))
        })
        .await;

    let Ok((running, pending)) = preview else {
        return respond(http::parts(&DomainError::new(
            DomainErrorClass::Internal,
            "Internal server error",
        )));
    };
    let (running_count, running) = samples(&running, "started_at");
    let (pending_count, pending) = samples(&pending, "created_at");
    respond((
        StatusCode::OK,
        json!({
            "running_count": running_count,
            "pending_count": pending_count,
            "running": running,
            "pending": pending,
        }),
    ))
}

fn samples(rows: &[Row], timestamp_field: &str) -> (i64, Vec<Value>) {
    let count = rows.first().map_or(0, |row| row.get(2));
    let samples = rows
        .iter()
        .map(|row| {
            let id: Uuid = row.get(0);
            let timestamp: DateTime<Utc> = row.get(1);
            let format = if timestamp.timestamp_subsec_micros() == 0 {
                "%Y-%m-%d %H:%M:%S%:z"
            } else {
                "%Y-%m-%d %H:%M:%S%.6f%:z"
            };
            json!({"id": id, (timestamp_field): timestamp.format(format).to_string()})
        })
        .collect();
    (count, samples)
}
