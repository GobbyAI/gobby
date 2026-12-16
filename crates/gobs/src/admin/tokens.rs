//! `GET /api/admin/tokens/timeseries` and `GET /api/admin/usage`: Python's
//! `get_token_timeseries` and `get_usage` over `TokenEventStore`
//! (`src/gobby/storage/token_events.py:435-597`).

use axum::body::Body;
use axum::http::{Response, StatusCode};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;

use super::query::{Checks, Filter, Pairs, selector};
use super::{Reach, internal, reply};

const GRANULARITIES: [&str; 3] = ["30m", "1h", "1d"];
const GRANULARITY_PATTERN: &str = "^(30m|1h|1d)$";

/// The event's UTC bucket start, spelled `YYYY-MM-DDTHH:MM:SSZ`.
fn bucket(granularity: &str) -> &'static str {
    match granularity {
        "30m" => {
            "to_char(date_trunc('hour', event_at AT TIME ZONE 'UTC') + \
             CASE WHEN EXTRACT(MINUTE FROM event_at AT TIME ZONE 'UTC') < 30 \
             THEN INTERVAL '0 minutes' ELSE INTERVAL '30 minutes' END, \
             'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
        }
        "1d" => {
            "to_char(date_trunc('day', event_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
        }
        _ => {
            "to_char(date_trunc('hour', event_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
        }
    }
}

/// Python's `_window_where`: the last `hours` (zero is all time), the selector and the
/// caller's reach. `Err` when the selector is not a project id.
fn window(hours: i64, selector: Option<&str>, reach: Reach) -> Result<Filter, uuid::Error> {
    let mut filter = Filter::default();
    if hours > 0 {
        filter.newer_than("event_at", hours, "hour");
    }
    filter.project(selector)?;
    filter.reach(reach);
    Ok(filter)
}

pub(crate) async fn timeseries(pool: Option<&Pool>, reach: Reach, pairs: &Pairs) -> Response<Body> {
    let mut checks = Checks::default();
    let hours = checks.int(pairs, "hours", Some(24), 0, 8_760).unwrap_or(24);
    let granularity = checks.pattern(
        pairs,
        "granularity",
        "1h",
        &GRANULARITIES,
        GRANULARITY_PATTERN,
    );
    if let Some(refusal) = checks.refusal() {
        return refusal;
    }
    let Ok(filter) = window(hours, selector(pairs), reach) else {
        return internal();
    };
    let Some(pool) = pool else {
        return internal();
    };
    let Ok(client) = pool.get().await else {
        return reply(gobby_core::domain_error::http::python::hub_unavailable());
    };
    let sql = format!(
        "SELECT {} AS bucket, COALESCE(SUM(input_tokens + output_tokens), 0) AS tokens_spent \
         FROM token_events WHERE 1=1{} GROUP BY bucket ORDER BY bucket ASC",
        bucket(granularity),
        filter.sql()
    );
    let Ok(rows) = client.query(&sql, &filter.params()).await else {
        return internal();
    };
    let buckets: Vec<Value> = rows
        .iter()
        .filter_map(|row| {
            let timestamp: Option<String> = row.get(0);
            timestamp.map(
                |timestamp| json!({"timestamp": timestamp, "tokens_spent": row.get::<_, i64>(1)}),
            )
        })
        .collect();
    reply((
        StatusCode::OK,
        json!({"hours": hours, "granularity": granularity, "buckets": buckets}),
    ))
}

pub(crate) async fn usage(pool: Option<&Pool>, reach: Reach, pairs: &Pairs) -> Response<Body> {
    let mut checks = Checks::default();
    let hours = checks.int(pairs, "hours", Some(0), 0, 8_760).unwrap_or(0);
    if let Some(refusal) = checks.refusal() {
        return refusal;
    }
    // Python answers any failure to read the breakdown with an empty one.
    let breakdown = match (pool, window(hours, selector(pairs), reach)) {
        (Some(pool), Ok(filter)) => match pool.get().await {
            Ok(client) => breakdown(&client, &filter).await.ok(),
            Err(_) => None,
        },
        _ => None,
    };
    let (totals, by_source, by_model) =
        breakdown.unwrap_or_else(|| (sums(None), Map::new(), Map::new()));
    reply((
        StatusCode::OK,
        json!({"hours": hours, "totals": totals, "by_source": by_source, "by_model": by_model}),
    ))
}

const SUMS: &str = "COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
                    COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_creation_tokens), 0), \
                    COUNT(DISTINCT session_id)";

/// The five sums of a breakdown row, starting at column `at`; zeros for no row.
fn sums(row: Option<(&tokio_postgres::Row, usize)>) -> Value {
    let get = |offset: usize| row.map_or(0, |(row, at)| row.get::<_, i64>(at + offset));
    json!({
        "input_tokens": get(0),
        "output_tokens": get(1),
        "cache_read_tokens": get(2),
        "cache_creation_tokens": get(3),
        "session_count": get(4),
    })
}

async fn breakdown(
    client: &Client,
    filter: &Filter,
) -> Result<(Value, Map<String, Value>, Map<String, Value>), tokio_postgres::Error> {
    let scope = filter.sql();
    let params = filter.params();
    let sql = format!("SELECT {SUMS} FROM token_events WHERE 1=1{scope}");
    let totals = client.query(&sql, &params).await?;
    let totals = sums(totals.first().map(|row| (row, 0)));

    let sql = format!(
        "SELECT source, {SUMS} FROM token_events WHERE 1=1{scope} GROUP BY source ORDER BY source"
    );
    let mut by_source = Map::new();
    for row in client.query(&sql, &params).await? {
        let source: Option<String> = row.get(0);
        let source = source
            .filter(|source| !source.is_empty())
            .unwrap_or_else(|| "unknown".into());
        by_source.insert(source, sums(Some((&row, 1))));
    }

    let sql = format!(
        "SELECT COALESCE(model_family, 'unknown'), {SUMS} FROM token_events WHERE 1=1{scope} \
         GROUP BY model_family \
         ORDER BY COALESCE(SUM(input_tokens), 0) + COALESCE(SUM(output_tokens), 0) DESC"
    );
    let mut by_model = Map::new();
    for row in client.query(&sql, &params).await? {
        let model: String = row.get(0);
        let model = if model.is_empty() {
            "unknown".to_owned()
        } else {
            model
        };
        by_model.insert(model, sums(Some((&row, 1))));
    }
    Ok((totals, by_source, by_model))
}
