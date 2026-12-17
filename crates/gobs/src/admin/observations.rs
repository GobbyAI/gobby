//! `GET /api/observations/unmodeled`: Python's `list_unmodeled_observations`
//! (`routes/observations.py:22-37`) over the store's discovery worklist.
//!
//! An observation carries no project, so no project scopes the list. A confined caller is
//! refused before any query (coordinator ruling 3a6863d1); Python serves it every row.

use axum::body::Body;
use axum::http::{Response, StatusCode};
use gobby_core::admission::Refusal;
use gobby_core::domain_error::http::python;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::metrics::iso;
use super::query::{Checks, Pairs};
use super::{Reach, internal, reply};
use crate::observations::{COUNT_SEMANTICS, ObservationRow, list_observations};

pub(crate) async fn unmodeled(pool: Option<&Pool>, reach: Reach, pairs: &Pairs) -> Response<Body> {
    // The front door's browser scope refuses first; this keeps the handler from ever
    // reading the unscoped list for a confined caller.
    if let Reach::Confined(_) = reach {
        return Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
            .into_response();
    }
    let mut checks = Checks::default();
    let limit = checks.int(pairs, "limit", Some(50), 1, 500).unwrap_or(50);
    if let Some(refusal) = checks.refusal() {
        return refusal;
    }
    let Some(pool) = pool else {
        return internal();
    };
    let Ok(client) = pool.get().await else {
        return reply(python::hub_unavailable());
    };
    let source = pairs.get("source").map(String::as_str);
    let kind = pairs.get("kind").map(String::as_str);
    // The checks bound the limit to 1..=500.
    let limit = i32::try_from(limit).unwrap_or(500);
    let Ok(rows) = list_observations(&client, source, kind, limit).await else {
        return internal();
    };
    let observations: Vec<Value> = rows.iter().map(projection).collect();
    reply((
        StatusCode::OK,
        json!({"count_semantics": COUNT_SEMANTICS, "observations": observations}),
    ))
}

/// Python's `row.__dict__` through FastAPI's encoder.
fn projection(row: &ObservationRow) -> Value {
    json!({
        "source": row.source,
        "kind": row.kind,
        "name": row.name,
        "server_name": row.server_name,
        "tool_type": row.tool_type,
        "count": row.count,
        "first_seen_at": iso(row.first_seen_at),
        "last_seen_at": iso(row.last_seen_at),
        "example_session_id": row.example_session_id,
        "sample_keys": row.sample_keys,
        "sample_hash": row.sample_hash,
    })
}
