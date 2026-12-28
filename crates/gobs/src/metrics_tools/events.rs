use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Error};
use uuid::Uuid;

use super::text;

const USAGE: &str = "
    WITH scoped AS (
        SELECT * FROM token_events
        WHERE ($1::uuid IS NULL OR project_id = $1)
          AND ($2::double precision <= 0 OR event_at >= now() - $2 * interval '1 day')
    ),
    grouped AS (
        SELECT source, model_family, GROUPING(source, model_family) AS dimension,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
            COUNT(DISTINCT session_id) AS session_count
        FROM scoped GROUP BY GROUPING SETS ((), (source), (model_family))
    )
    SELECT dimension, COALESCE(NULLIF(source, ''), NULLIF(model_family, ''), 'unknown'),
           jsonb_build_object(
               'input_tokens', input_tokens, 'output_tokens', output_tokens,
               'cache_read_tokens', cache_read_tokens, 'cache_creation_tokens', cache_creation_tokens,
               'session_count', session_count
           )
    FROM grouped";

pub(super) async fn usage(
    client: &Client,
    project: Option<Uuid>,
    days: i64,
) -> Result<Value, Error> {
    let mut total = Value::Null;
    let mut sources = Map::new();
    let mut models = Map::new();
    for row in client.query(USAGE, &[&project, &(days as f64)]).await? {
        let dimension: i32 = row.try_get(0)?;
        let group: String = row.try_get(1)?;
        let value: Value = row.try_get(2)?;
        match dimension {
            1 => {
                sources.insert(group, value);
            }
            2 => {
                models.insert(group, value);
            }
            _ => total = value,
        }
    }
    Ok(json!({"usage": {
        "total_input_tokens": total["input_tokens"],
        "total_output_tokens": total["output_tokens"],
        "total_cache_creation_tokens": total["cache_creation_tokens"],
        "total_cache_read_tokens": total["cache_read_tokens"],
        "session_count": total["session_count"],
        "usage_by_model": models,
        "usage_by_source": sources,
        "period_days": days,
    }}))
}

pub(super) async fn session_tools(
    client: &Client,
    project: Option<Uuid>,
    session: &str,
) -> Result<Value, Error> {
    let result = client.query_one(
        "WITH grouped AS (
            SELECT server_name, name AS tool_name, COUNT(*) AS call_count,
                COUNT(*) FILTER (WHERE success) AS success_count,
                COUNT(*) FILTER (WHERE NOT success) AS failure_count,
                round(AVG(latency_ms)::numeric, 2) AS avg_latency_ms,
                round(SUM(latency_ms::double precision)::numeric, 2) AS total_latency_ms
            FROM metrics_events
            WHERE session_id = $1::text::uuid AND event_type = 'tool_call'
              AND ($2::uuid IS NULL OR project_id = $2)
            GROUP BY server_name, name
         )
         SELECT COALESCE(jsonb_agg(to_jsonb(grouped) ORDER BY call_count DESC, server_name, tool_name),
                         '[]'::jsonb), COUNT(*), COALESCE(SUM(call_count), 0)::bigint
         FROM grouped",
        &[&session, &project],
    ).await?;
    Ok(json!({
        "session_id": session, "tools": result.try_get::<_, Value>(0)?,
        "total_tools": result.try_get::<_, i64>(1)?, "total_calls": result.try_get::<_, i64>(2)?,
    }))
}

pub(super) async fn grouped(
    client: &Client,
    project: Option<Uuid>,
    session: Option<&str>,
    hours: i64,
    rule: bool,
) -> Result<Value, Error> {
    let sql = if rule {
        "WITH grouped AS (
            SELECT name AS rule_name, COUNT(*) AS block_count,
                round(AVG(latency_ms)::numeric, 2) AS avg_latency_ms
            FROM metrics_events
            WHERE event_type = 'rule_eval' AND result = 'block'
              AND ($1::uuid IS NULL OR project_id = $1)
              AND ($2::text IS NULL OR session_id = $2::uuid)
              AND created_at >= now() - $3::double precision * interval '1 hour'
            GROUP BY name
         )
         SELECT COALESCE(jsonb_agg(to_jsonb(grouped) ORDER BY block_count DESC, rule_name), '[]'::jsonb),
             jsonb_build_object('total_blocks', COALESCE(SUM(block_count), 0), 'unique_rules', COUNT(*))
         FROM grouped"
    } else {
        "WITH grouped AS (
            SELECT name AS skill_name, event_type, COUNT(*) AS count,
                round(AVG(latency_ms)::numeric, 2) AS avg_latency_ms
            FROM metrics_events
            WHERE event_type IN ('skill_search', 'skill_invoke')
              AND ($1::uuid IS NULL OR project_id = $1)
              AND ($2::text IS NULL OR session_id = $2::uuid)
              AND created_at >= now() - $3::double precision * interval '1 hour'
            GROUP BY name, event_type
         )
         SELECT COALESCE(jsonb_agg(to_jsonb(grouped) ORDER BY count DESC, skill_name, event_type), '[]'::jsonb),
             jsonb_build_object(
                 'total_searches', COALESCE(SUM(count) FILTER (WHERE event_type = 'skill_search'), 0),
                 'total_invocations', COALESCE(SUM(count) FILTER (WHERE event_type = 'skill_invoke'), 0),
                 'unique_skills', COUNT(DISTINCT skill_name)
             )
         FROM grouped"
    };
    let row = client
        .query_one(sql, &[&project, &session, &(hours as f64)])
        .await?;
    let entries = if rule { "rules" } else { "skills" };
    Ok(json!({
        "hours": hours, (entries): row.try_get::<_, Value>(0)?,
        "summary": row.try_get::<_, Value>(1)?,
    }))
}

pub(super) async fn timeseries(
    client: &Client,
    project: Option<Uuid>,
    args: &Value,
) -> Result<Value, Error> {
    let event = args["event_type"].as_str().unwrap_or("tool_call");
    let range = args["time_range"].as_str().unwrap_or("24h");
    let metric = text(args, "name");
    let session = text(args, "session_id");
    let hours = match range {
        "1h" => Some(1.0_f64),
        "6h" => Some(6.0),
        "12h" => Some(12.0),
        "7d" => Some(168.0),
        "30d" => Some(720.0),
        "all" => None,
        _ => Some(24.0),
    };
    let bucket_size = match range {
        "1h" | "6h" => "minute",
        "12h" | "24h" => "hour",
        _ => "day",
    };
    let format = if bucket_size == "day" {
        "YYYY-MM-DD"
    } else {
        "YYYY-MM-DD\"T\"HH24:MI:SS"
    };
    let rule = event == "rule_eval";
    let rows = client
        .query(
            "SELECT to_char(date_trunc($1, created_at AT TIME ZONE 'UTC'), $2) AS bucket,
            COUNT(*) AS call_count, COUNT(*) FILTER (WHERE success) AS success_count,
            COUNT(*) FILTER (WHERE NOT success) AS failure_count,
            round(AVG(latency_ms)::numeric, 2)::double precision AS avg_latency_ms,
            COUNT(*) FILTER (WHERE result = 'block') AS block_count,
            COUNT(*) FILTER (WHERE result = 'allow') AS allow_count
         FROM metrics_events
         WHERE event_type = $3 AND (NOT $4 OR result = 'block')
           AND ($5::uuid IS NULL OR project_id = $5)
           AND ($6::text IS NULL OR name = $6)
           AND ($7::text IS NULL OR session_id = $7::uuid)
           AND ($8::double precision IS NULL OR created_at >= now() - $8 * interval '1 hour')
         GROUP BY bucket ORDER BY bucket",
            &[
                &bucket_size,
                &format,
                &event,
                &rule,
                &project,
                &metric,
                &session,
                &hours,
            ],
        )
        .await?;
    let mut buckets = Vec::with_capacity(rows.len());
    for row in rows {
        let bucket = client_row_bucket(&row, rule)?;
        buckets.push(bucket);
    }
    let mut result = json!({"range": range, "bucket_size": bucket_size, "event_type": event, "buckets": buckets});
    if range == "all" {
        result["archive_totals"] = archive(client, project, event, metric).await?;
    }
    Ok(result)
}

fn client_row_bucket(row: &tokio_postgres::Row, rule: bool) -> Result<Value, Error> {
    let mut value = json!({
        "bucket": row.try_get::<_, &str>(0)?,
        "call_count": row.try_get::<_, i64>(1)?,
        "success_count": row.try_get::<_, i64>(2)?,
        "failure_count": row.try_get::<_, i64>(3)?,
        "avg_latency_ms": row.try_get::<_, Option<f64>>(4)?,
        "block_count": row.try_get::<_, i64>(5)?,
    });
    if !rule {
        value["allow_count"] = json!(row.try_get::<_, i64>(6)?);
    }
    Ok(value)
}

async fn archive(
    client: &Client,
    project: Option<Uuid>,
    event: &str,
    name: Option<&str>,
) -> Result<Value, Error> {
    let rule = event == "rule_eval";
    let (columns, order) = if rule {
        (
            "event_type, project_id, server_name, name, block_count",
            "block_count",
        )
    } else {
        (
            "event_type, project_id, server_name, name, call_count, success_count,
          failure_count, total_latency_ms, block_count, allow_count",
            "call_count",
        )
    };
    let sql = format!(
        "SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t.{order} DESC, t.name), '[]'::jsonb)
         FROM (SELECT {columns} FROM metrics_events_archive
               WHERE ($1::uuid IS NULL OR project_id = $1)
                 AND ($2::text = '' OR event_type = $2)
                 AND ($3::text IS NULL OR name = $3)
                 AND (NOT $4 OR block_count > 0)) t"
    );
    client
        .query_one(&sql, &[&project, &event, &name, &rule])
        .await?
        .try_get(0)
}
