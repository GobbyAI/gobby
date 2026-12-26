use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Value, json};
use tokio_postgres::{Client, Error, Row};
use uuid::Uuid;

use crate::authority::admit;
use crate::usage_ledger::iso;

// PostgreSQL's real text output is what the Python driver reads for these fields.
const COLUMNS: &str = "id, project_id, server_name, tool_name, call_count, success_count,
    failure_count, total_latency_ms::text::double precision AS total_latency_ms,
    avg_latency_ms::text::double precision AS avg_latency_ms, last_called_at, created_at, updated_at";

fn count(row: &Row, key: &str) -> Result<i32, Error> {
    row.try_get(key)
}

fn ratio(numerator: f64, calls: i64) -> Option<f64> {
    (calls > 0).then(|| numerator / calls as f64)
}

fn timestamp(row: &Row, key: &str) -> Result<Option<String>, Error> {
    Ok(row.try_get::<_, Option<DateTime<Utc>>>(key)?.map(iso))
}

fn tool_row(row: &Row) -> Result<Value, Error> {
    let id: Uuid = row.try_get("id")?;
    let project: Uuid = row.try_get("project_id")?;
    let calls = row.try_get::<_, i32>("call_count")?;
    let successes = row.try_get::<_, i32>("success_count")?;
    Ok(json!({
        "id": id.to_string(),
        "project_id": project.to_string(),
        "server_name": row.try_get::<_, &str>("server_name")?,
        "tool_name": row.try_get::<_, &str>("tool_name")?,
        "call_count": calls,
        "success_count": successes,
        "failure_count": count(row, "failure_count")?,
        "total_latency_ms": row.try_get::<_, f64>("total_latency_ms")?,
        "avg_latency_ms": row.try_get::<_, Option<f64>>("avg_latency_ms")?,
        "success_rate": ratio(f64::from(successes), i64::from(calls)),
        "last_called_at": timestamp(row, "last_called_at")?,
        "created_at": timestamp(row, "created_at")?,
        "updated_at": timestamp(row, "updated_at")?,
    }))
}

pub(super) async fn metrics(
    client: &Client,
    project: Option<Uuid>,
    server: Option<&str>,
    tool: Option<&str>,
) -> Result<Value, Error> {
    let rows = client
        .query(
            &format!(
                "SELECT {COLUMNS} FROM tool_metrics
            WHERE ($1::uuid IS NULL OR project_id = $1)
              AND ($2::text IS NULL OR server_name = $2)
              AND ($3::text IS NULL OR tool_name = $3)
            ORDER BY call_count DESC, id"
            ),
            &[&project, &server, &tool],
        )
        .await?;
    let mut calls = 0;
    let mut successes = 0;
    let mut failures = 0;
    let mut latency = 0.0;
    let mut tools = Vec::with_capacity(rows.len());
    for row in &rows {
        calls += i64::from(count(row, "call_count")?);
        successes += i64::from(count(row, "success_count")?);
        failures += i64::from(count(row, "failure_count")?);
        latency += row.try_get::<_, f64>("total_latency_ms")?;
        tools.push(tool_row(row)?);
    }
    Ok(json!({"metrics": {
        "tools": tools,
        "summary": {
            "total_tools": tools.len(), "total_calls": calls, "total_success": successes,
            "total_failure": failures, "overall_success_rate": ratio(successes as f64, calls),
            "overall_avg_latency_ms": ratio(latency, calls),
        }
    }}))
}

pub(super) async fn top(
    client: &Client,
    project: Option<Uuid>,
    limit: i64,
    order: Option<&str>,
) -> Result<Value, Error> {
    let order = match order {
        Some("success_count") => "success_count",
        Some("avg_latency_ms") => "avg_latency_ms",
        _ => "call_count",
    };
    let rows = client
        .query(
            &format!(
                "SELECT {COLUMNS} FROM tool_metrics
            WHERE ($1::uuid IS NULL OR project_id = $1)
            ORDER BY {order} DESC, id LIMIT $2"
            ),
            &[&project, &limit],
        )
        .await?;
    let tools = rows.iter().map(tool_row).collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"tools": tools, "count": tools.len()}))
}

pub(super) async fn failing(
    client: &Client,
    project: Option<Uuid>,
    limit: i64,
    threshold: f64,
) -> Result<Value, Error> {
    let rows = client.query(
        &format!("SELECT {COLUMNS},
                (failure_count::real / NULLIF(call_count, 0)::real)::text::double precision AS failure_rate
            FROM tool_metrics WHERE ($1::uuid IS NULL OR project_id = $1) AND call_count > 0
              AND failure_count::real / NULLIF(call_count, 0)::real >= $2::double precision
            ORDER BY failure_rate DESC, id LIMIT $3"),
        &[&project, &threshold, &limit],
    ).await?;
    let mut tools = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut value = tool_row(row)?;
        value["failure_rate"] = json!(row.try_get::<_, f64>("failure_rate")?);
        tools.push(value);
    }
    Ok(json!({"tools": tools, "count": tools.len(), "threshold": threshold}))
}

pub(super) async fn success_rate(
    client: &Client,
    project: Option<Uuid>,
    server: &str,
    tool: &str,
) -> Result<Value, Error> {
    let mut rate = None;
    if let Some(project) = project
        && let Some(row) = client
            .query_opt(
                "SELECT call_count, success_count FROM tool_metrics
             WHERE project_id = $1 AND server_name = $2 AND tool_name = $3",
                &[&project, &server, &tool],
            )
            .await?
    {
        rate = ratio(
            f64::from(count(&row, "success_count")?),
            i64::from(count(&row, "call_count")?),
        );
    }
    Ok(json!({"server_name": server, "tool_name": tool, "success_rate": rate}))
}

pub(super) async fn retention(client: &Client, project: Option<Uuid>) -> Result<Value, Error> {
    let row = client
        .query_one(
            "SELECT COUNT(*) AS total, MIN(last_called_at) AS oldest,
          MAX(last_called_at) AS newest, SUM(call_count) AS calls
         FROM tool_metrics WHERE ($1::uuid IS NULL OR project_id = $1)",
            &[&project],
        )
        .await?;
    Ok(json!({"stats": {
        "total_metrics": row.try_get::<_, i64>("total")?,
        "oldest_metric": timestamp(&row, "oldest")?,
        "newest_metric": timestamp(&row, "newest")?,
        "total_calls_recorded": row.try_get::<_, Option<i64>>("calls")?,
    }}))
}

pub(super) async fn reset(
    pool: &Pool,
    project: Uuid,
    server: Option<&str>,
    tool: Option<&str>,
) -> Result<u64, TransactionError> {
    admit(pool)?;
    pool.fenced_transaction(None, async |tx| {
        tx.execute(
            "DELETE FROM tool_metrics WHERE project_id = $1
              AND ($2::text IS NULL OR server_name = $2)
              AND ($3::text IS NULL OR tool_name = $3)",
            &[&project, &server, &tool],
        )
        .await
        .map_err(TransactionError::from)
    })
    .await
}
