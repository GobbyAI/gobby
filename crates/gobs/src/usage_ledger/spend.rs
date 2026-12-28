use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use super::{LedgerError, Subject};

pub(super) struct Spend {
    pub(super) reported: Value,
    pub(super) unattributed: Value,
    pub(super) since: Option<DateTime<Utc>>,
    pub(super) claimed_ms: i64,
    pub(super) coverage: Vec<Value>,
}

// Closed intervals touch a run at either endpoint. A run belongs to a task only
// when one claim covers the entire run and no competing claim starts in its span.
const RUNS: &str = "
    WITH claims AS (
        SELECT i.* FROM task_claim_intervals i JOIN tasks t ON t.id = i.task_id
        JOIN sessions s ON s.id = i.session_id
        WHERE NOT $2::boolean AND i.task_id = $1::uuid
          AND ($3::uuid IS NULL OR (s.project_id = $3 AND t.project_id = $3))
    ),
    candidates AS (
        SELECT r.* FROM session_reported_usage r
        WHERE CASE WHEN $2 THEN r.session_id = $1 AND ($3 IS NULL OR EXISTS (
            SELECT 1 FROM sessions s WHERE s.id = r.session_id AND s.project_id = $3
        )) ELSE r.session_id IN (SELECT session_id FROM claims) END
    ),
    scoped AS (
        SELECT r.*, CASE WHEN $2 THEN true ELSE
            (SELECT COUNT(*) FROM claims c WHERE c.session_id = r.session_id
             AND c.claimed_at <= r.started_at
             AND (c.released_at IS NULL OR r.observed_at <= c.released_at)) = 1
            AND NOT EXISTS (
                SELECT 1 FROM task_claim_intervals i WHERE i.session_id = r.session_id
                  AND i.claimed_at BETWEEN r.started_at AND r.observed_at
                  AND NOT (i.task_id = $1 AND i.claimed_at <= r.started_at
                           AND (i.released_at IS NULL OR r.observed_at <= i.released_at))
            )
            END AS attributed
        FROM candidates r
        WHERE $2 OR EXISTS (
            SELECT 1 FROM claims c WHERE c.session_id = r.session_id
              AND c.claimed_at <= r.observed_at
              AND (c.released_at IS NULL OR c.released_at >= r.started_at)
        )
    ),
    units AS (
        SELECT source, false AS overall, cost_unit, SUM(cost_amount)::text AS amount
        FROM scoped WHERE cost_unit IS NOT NULL AND cost_amount IS NOT NULL
        GROUP BY source, cost_unit
        UNION ALL
        SELECT NULL, true, cost_unit, SUM(cost_amount)::text
        FROM scoped WHERE attributed AND cost_unit IS NOT NULL AND cost_amount IS NOT NULL
        GROUP BY cost_unit
    )
    SELECT
        (SELECT jsonb_build_object(
            'runs', COUNT(*), 'incomplete_runs', COUNT(*) FILTER (WHERE NOT cost_complete),
            'by_unit', COALESCE((SELECT jsonb_object_agg(cost_unit, amount)
                                 FROM units WHERE overall), '{}'::jsonb),
            'api_duration_ms', SUM(api_duration_ms), 'wall_duration_ms', SUM(wall_duration_ms)
        ) FROM scoped WHERE attributed) AS reported,
        (SELECT COALESCE(jsonb_agg(jsonb_build_object(
            'run_key', run_key, 'session_id', session_id, 'source', source,
            'unit', cost_unit, 'amount', cost_amount::text
        ) ORDER BY session_id, run_key), '[]'::jsonb) FROM scoped WHERE NOT attributed) AS unattributed,
        (SELECT COALESCE(jsonb_object_agg(source, stats), '{}'::jsonb) FROM (
            SELECT source, jsonb_build_object(
                'mode', 'reported', 'runs', COUNT(*),
                'incomplete_runs', COUNT(*) FILTER (WHERE NOT cost_complete),
                'amounts', COALESCE((SELECT jsonb_object_agg(cost_unit, amount) FROM units
                                     WHERE NOT overall AND units.source = scoped.source), '{}'::jsonb)
            ) AS stats FROM scoped GROUP BY source
        ) per_source) AS by_source,
        (SELECT MIN(claimed_at) FROM claims) AS since,
        (SELECT COALESCE(TRUNC(SUM(EXTRACT(EPOCH FROM
            (COALESCE(released_at, now()) - claimed_at))) * 1000), 0)::bigint FROM claims) AS claimed_ms";

pub(super) async fn read(
    client: &Client,
    subject: Subject,
    project: Option<Uuid>,
    unkeyed: &BTreeMap<String, i64>,
) -> Result<Spend, LedgerError> {
    let row = client
        .query_one(RUNS, &[&subject.id(), &subject.is_session(), &project])
        .await?;
    let by_source: Value = row.try_get("by_source")?;
    let mut sources: BTreeSet<&str> = unkeyed.keys().map(String::as_str).collect();
    if let Some(stats) = by_source.as_object() {
        sources.extend(stats.keys().map(String::as_str));
    }
    let coverage = sources
        .into_iter()
        .map(|source| {
            coverage(
                source,
                by_source.get(source),
                unkeyed.get(source).copied().unwrap_or(0),
            )
        })
        .collect();
    Ok(Spend {
        reported: row.try_get("reported")?,
        unattributed: row.try_get("unattributed")?,
        since: row.try_get("since")?,
        claimed_ms: row.try_get("claimed_ms")?,
        coverage,
    })
}

fn unknown(reason: &str) -> Value {
    json!({"mode": "unknown", "reason": reason})
}

fn coverage(source: &str, observed: Option<&Value>, unkeyed: i64) -> Value {
    let exact = json!({"mode": "exact"});
    let reported = json!({"mode": "reported"});
    let (tokens, api_calls, spend) = match source {
        "claude" => (exact.clone(), exact, reported),
        "codex" => (
            exact.clone(),
            exact,
            unknown("Codex reports an account credit balance only, shown in quota details."),
        ),
        "grok" => (exact, reported.clone(), reported),
        "droid" => (exact, unknown("Droid reports no per-call count."), reported),
        "qwen" => (
            exact,
            unknown("Qwen reports no per-call count."),
            unknown("Qwen reports no spend."),
        ),
        _ => {
            let unavailable = unknown(if source == "agy" {
                "AGY transcripts carry no usage."
            } else {
                "source has no coverage entry"
            });
            (unavailable.clone(), unavailable.clone(), unavailable)
        }
    };
    let spend_observed = if spend["mode"] == "unknown" {
        spend.clone()
    } else {
        observed
            .cloned()
            .unwrap_or_else(|| unknown("no reported run"))
    };
    json!({
        "source": source, "tokens": tokens, "api_calls": api_calls, "spend": spend,
        "spend_observed": spend_observed, "unkeyed_rows": unkeyed,
    })
}
