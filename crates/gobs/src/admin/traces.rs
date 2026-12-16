//! `GET /api/traces` and `GET /api/traces/{trace_id}`: Python's `list_traces` and
//! `get_trace` (`routes/traces.py:17-124`, `storage/spans.py:70-174`).
//!
//! A span names its project in `attributes_json.project_id`. A confined caller sees a
//! trace whose parentless root names its project or none. A trace without a parentless
//! span uses its earliest span as the root. Visible traces expose only spans in the
//! caller's project or without a project. Filtering precedes pagination and totals.

use axum::body::Body;
use axum::http::{Response, StatusCode};
use chrono::{DateTime, Utc};
use gobby_core::domain_error::http::python;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use tokio_postgres::{Client, Row};

use super::metrics::{iso, unavailable};
use super::query::{Checks, Filter, Pairs, selector};
use super::{Reach, internal, reply};

const SESSION: &str = "attributes_json->>'session_id'";
const SPAN_ORDER: &str = "start_time_ns ASC, span_id ASC";
const ROOT_ORDER: &str = "(parent_span_id IS NOT NULL), start_time_ns ASC, span_id ASC";

/// The `Visible` CTE: every span for the operator, the confined caller's spans otherwise.
/// Select the root before applying the caller's scope to the trace or any of its spans.
fn visible(reach: Reach, filter: &mut Filter) -> String {
    let Reach::Confined(project) = reach else {
        return "Visible AS (SELECT * FROM spans)".to_owned();
    };
    let claim = filter.bind(project.to_string());
    format!(
        "Roots AS (SELECT DISTINCT ON (trace_id) trace_id, \
         attributes_json->>'project_id' AS project \
         FROM spans ORDER BY trace_id, {ROOT_ORDER}), \
         Visible AS (SELECT s.* FROM spans s JOIN Roots r ON r.trace_id = s.trace_id \
         WHERE (r.project = {claim} OR r.project IS NULL) \
         AND (s.attributes_json->>'project_id' = {claim} \
         OR s.attributes_json->>'project_id' IS NULL))"
    )
}

/// A query parameter, with Python's falsy empty string read as absent.
fn present<'a>(pairs: &'a Pairs, name: &str) -> Option<&'a str> {
    pairs
        .get(name)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

pub(crate) async fn list(pool: Option<&Pool>, reach: Reach, pairs: &Pairs) -> Response<Body> {
    let mut checks = Checks::default();
    let limit = checks.int(pairs, "limit", Some(50), 1, 1000).unwrap_or(50);
    let offset = checks
        .int(pairs, "offset", Some(0), 0, i64::MAX)
        .unwrap_or(0);
    if let Some(refusal) = checks.refusal() {
        return refusal;
    }
    let Some(pool) = pool else {
        return unavailable();
    };
    let Ok(client) = pool.get().await else {
        return reply(python::hub_unavailable());
    };
    let session = present(pairs, "session_id");
    let traces = match roots(&client, reach, pairs, session, (limit, offset)).await {
        Ok(traces) => traces,
        Err(()) => return internal(),
    };
    let Ok(total) = total(&client, reach, session).await else {
        return internal();
    };
    let body = json!({"traces": traces, "total": total, "limit": limit, "offset": offset});
    reply((StatusCode::OK, body))
}

/// The root span of each trace in the page, most recently active first.
async fn roots(
    client: &Client,
    reach: Reach,
    pairs: &Pairs,
    session: Option<&str>,
    (limit, offset): (i64, i64),
) -> Result<Vec<Value>, ()> {
    let mut filter = Filter::default();
    let cte = visible(reach, &mut filter);
    let root_order = match reach {
        Reach::All => SPAN_ORDER,
        Reach::Confined(_) => ROOT_ORDER,
    };
    // Python's session branch ignores the project and status filters.
    let mut conditions = Vec::new();
    if let Some(session) = session {
        conditions.push(format!("{SESSION} = {}", filter.bind(session.to_owned())));
    } else {
        if let Some(project) = selector(pairs) {
            let project = filter.bind(project.to_owned());
            conditions.push(format!(
                "(attributes_json->>'project_id' = {project} \
                 OR attributes_json->>'project_id' IS NULL)"
            ));
        }
        if let Some(status) = present(pairs, "status") {
            conditions.push(format!("status = {}", filter.bind(status.to_owned())));
        }
    }
    let condition = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };
    let (limit, offset) = (filter.bind(limit), filter.bind(offset));
    let sql = format!(
        "WITH {cte}, \
         Active AS (SELECT trace_id, MAX(start_time_ns) AS last_activity FROM Visible \
         {condition} GROUP BY trace_id ORDER BY last_activity DESC, trace_id ASC \
         LIMIT {limit} OFFSET {offset}), \
         RootSpans AS (SELECT *, ROW_NUMBER() OVER (PARTITION BY trace_id \
         ORDER BY {root_order}) AS rn FROM Visible \
         WHERE trace_id IN (SELECT trace_id FROM Active)) \
         SELECT r.span_id, r.trace_id, r.name, r.status, r.start_time_ns, r.end_time_ns, \
         r.attributes_json->'project_id', r.created_at \
         FROM RootSpans r JOIN Active a ON r.trace_id = a.trace_id \
         WHERE r.rn = 1 ORDER BY a.last_activity DESC, a.trace_id ASC"
    );
    let rows = client.query(&sql, &filter.params()).await.map_err(|_| ())?;
    rows.iter().map(|row| trace(row).map_err(|_| ())).collect()
}

/// Python's `total`: distinct session traces, else every span the caller may see.
async fn total(client: &Client, reach: Reach, session: Option<&str>) -> Result<i64, ()> {
    let mut filter = Filter::default();
    let sql = match (session, reach) {
        (Some(session), _) => {
            let cte = visible(reach, &mut filter);
            let session = filter.bind(session.to_owned());
            format!(
                "WITH {cte} SELECT COUNT(DISTINCT trace_id) FROM Visible \
                 WHERE {SESSION} = {session}"
            )
        }
        (None, Reach::All) => "SELECT COUNT(*) FROM spans".to_owned(),
        (None, Reach::Confined(_)) => {
            format!(
                "WITH {} SELECT COUNT(*) FROM Visible",
                visible(reach, &mut filter)
            )
        }
    };
    let row = client
        .query_one(&sql, &filter.params())
        .await
        .map_err(|_| ())?;
    row.try_get(0).map_err(|_| ())
}

/// Python's `_span_to_trace_record` over a root span.
fn trace(row: &Row) -> Result<Value, tokio_postgres::Error> {
    let start: i64 = row.try_get(4)?;
    let end: Option<i64> = row.try_get(5)?;
    // Python rounds a float duration when both ends are set and non-zero, else answers 0.
    let duration = match end {
        Some(end) if end != 0 && start != 0 => {
            let elapsed_ns = i128::from(end) - i128::from(start);
            let elapsed_ms = elapsed_ns as f64 / 1_000_000.0;
            json!(
                format!("{elapsed_ms:.2}")
                    .parse::<f64>()
                    .unwrap_or(elapsed_ms)
            )
        }
        _ => json!(0),
    };
    let project: Option<Value> = row.try_get(6)?;
    let created: Option<DateTime<Utc>> = row.try_get(7)?;
    Ok(json!({
        "id": row.try_get::<_, String>(0)?,
        "project_id": project.unwrap_or_else(|| json!("")),
        "trace_id": row.try_get::<_, String>(1)?,
        "root_span_name": row.try_get::<_, String>(2)?,
        "status": row.try_get::<_, Option<String>>(3)?,
        "start_time_ns": start,
        "end_time_ns": end,
        "duration_ms": duration,
        "timestamp": created.map(iso),
    }))
}

pub(crate) async fn detail(pool: Option<&Pool>, reach: Reach, id: &str) -> Response<Body> {
    let Some(pool) = pool else {
        return unavailable();
    };
    let Ok(client) = pool.get().await else {
        return reply(python::hub_unavailable());
    };
    let mut filter = Filter::default();
    let cte = visible(reach, &mut filter);
    let trace_id = filter.bind(id.to_owned());
    let sql = format!(
        "WITH {cte} SELECT span_id, trace_id, parent_span_id, name, kind, status, \
         start_time_ns, end_time_ns, COALESCE(attributes_json::text, '{{}}'), \
         COALESCE(events_json::text, '[]') FROM Visible WHERE trace_id = {trace_id} \
         ORDER BY {SPAN_ORDER}"
    );
    let Ok(rows) = client.query(&sql, &filter.params()).await else {
        return internal();
    };
    let Ok(spans) = rows.iter().map(span).collect::<Result<Vec<_>, _>>() else {
        return internal();
    };
    if spans.is_empty() {
        let body = json!({"detail": format!("Trace {id} not found")});
        return reply((StatusCode::NOT_FOUND, body));
    }
    let root = spans
        .iter()
        .find(|span| span["parent_id"].is_null())
        .or_else(|| spans.first())
        .cloned();
    let body = json!({"trace_id": id, "spans": spans, "root_span": root});
    reply((StatusCode::OK, body))
}

/// Python's `_span_to_span_record`.
fn span(row: &Row) -> Result<Value, tokio_postgres::Error> {
    let span_id: String = row.try_get(0)?;
    Ok(json!({
        "id": span_id.clone(),
        "trace_id": row.try_get::<_, String>(1)?,
        "span_id": span_id,
        "parent_id": row.try_get::<_, Option<String>>(2)?,
        "name": row.try_get::<_, String>(3)?,
        "kind": row.try_get::<_, Option<String>>(4)?,
        "status": row.try_get::<_, Option<String>>(5)?,
        "start_time_ns": row.try_get::<_, i64>(6)?,
        "end_time_ns": row.try_get::<_, Option<i64>>(7)?,
        "attributes_json": row.try_get::<_, String>(8)?,
        "events_json": row.try_get::<_, String>(9)?,
    }))
}
