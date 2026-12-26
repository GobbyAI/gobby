//! `GET /api/admin/stats`: Python's `get_stats` (`routes/admin/_stats.py:46-268`).
//!
//! The project selector filters tasks, sessions and memory; Python's metric sections
//! count every project. A confined caller's reach filters every section.

use axum::body::Body;
use axum::http::{Response, StatusCode};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Row};

use super::query::{Checks, Filter, Pairs, selector};
use super::{Reach, internal, reply};

/// Python's `TaskState` values, each counted from zero.
const TASK_STATES: [&str; 7] = [
    "open",
    "in_progress",
    "blocked",
    "needs_human",
    "escalated",
    "deferred",
    "closed",
];

/// The session statuses Python counts by name.
const SESSION_STATUSES: [&str; 5] = ["active", "paused", "waiting", "idle", "awaiting_handoff"];

/// `projected_task_state_sql('task')` (`src/gobby/storage/tasks/_queries.py:53`): an open
/// or in-progress task with a merge block or an open external blocker reads as blocked.
pub(crate) const TASK_STATE: &str = "CASE
    WHEN task.state_bucket IN ('open', 'in_progress')
        AND (COALESCE(task.blocked_by_merge, FALSE)
             OR EXISTS (
                SELECT 1 FROM task_dependencies d
                JOIN tasks blocker ON d.depends_on = blocker.id
                WHERE d.task_id = task.id
                  AND d.dep_type = 'blocks'
                  AND blocker.closed_at IS NULL
                  AND NOT EXISTS (
                      WITH RECURSIVE ancestors(ancestor_id, path, depth) AS (
                          SELECT blocker.parent_task_id,
                                 ARRAY[blocker.id, blocker.parent_task_id],
                                 1
                          WHERE blocker.parent_task_id IS NOT NULL
                          UNION ALL
                          SELECT p.parent_task_id, a.path || p.parent_task_id, a.depth + 1
                          FROM tasks p
                          JOIN ancestors a ON p.id = a.ancestor_id
                          WHERE p.parent_task_id IS NOT NULL
                            AND a.depth < 100
                            AND NOT p.parent_task_id = ANY(a.path)
                      )
                      SELECT 1 FROM ancestors WHERE ancestor_id = task.id
                  )
             ))
    THEN 'blocked'
    ELSE task.state_bucket
END";

struct Window {
    days: i64,
    hours: Option<i64>,
}

impl Window {
    /// Hours win over days; zero of either means all time.
    fn apply(&self, filter: &mut Filter, column: &str) {
        match self.hours {
            Some(hours) if hours > 0 => filter.newer_than(column, hours, "hour"),
            None if self.days > 0 => filter.newer_than(column, self.days, "day"),
            _ => {}
        }
    }
}

pub(crate) async fn serve(pool: Option<&Pool>, reach: Reach, pairs: &Pairs) -> Response<Body> {
    let mut checks = Checks::default();
    let days = checks.int(pairs, "days", Some(0), 0, 36_500).unwrap_or(0);
    let hours = checks.int(pairs, "hours", None, 0, 8_760);
    if let Some(refusal) = checks.refusal() {
        return refusal;
    }
    let window = Window { days, hours };
    let Some(pool) = pool else {
        return internal();
    };
    let Ok(client) = pool.get().await else {
        return reply(gobby_core::domain_error::http::python::hub_unavailable());
    };
    match stats(&client, &window, selector(pairs), reach).await {
        Ok(body) => reply((StatusCode::OK, body)),
        Err(()) => internal(),
    }
}

/// The selector and window filter of the task, session and memory sections.
fn scoped(window: &Window, selector: Option<&str>, reach: Reach) -> Result<Filter, ()> {
    let mut filter = Filter::default();
    window.apply(&mut filter, "created_at");
    filter.project(selector).map_err(|_| ())?;
    filter.reach(reach);
    Ok(filter)
}

async fn rows(client: &Client, sql: &str, filter: &Filter) -> Result<Vec<Row>, ()> {
    client.query(sql, &filter.params()).await.map_err(|_| ())
}

async fn stats(
    client: &Client,
    window: &Window,
    selector: Option<&str>,
    reach: Reach,
) -> Result<Value, ()> {
    let filter = scoped(window, selector, reach)?;
    let tasks = tasks(client, &filter).await?;
    let sessions = sessions(client, &filter).await?;
    let memory = memory(client, &filter).await?;
    let metrics = metrics(client, window, reach).await?;
    Ok(json!({
        "days": window.days,
        "hours": window.hours,
        "tasks": tasks,
        "sessions": sessions,
        "memory": memory,
        "metrics": metrics,
    }))
}

async fn tasks(client: &Client, filter: &Filter) -> Result<Value, ()> {
    let mut counts: Map<String, Value> = TASK_STATES
        .iter()
        .map(|state| ((*state).to_owned(), json!(0)))
        .collect();
    let sql = format!(
        "SELECT {TASK_STATE} AS task_state, COUNT(*) AS cnt FROM tasks task \
         WHERE 1=1{} GROUP BY task_state",
        filter.sql()
    );
    for row in rows(client, &sql, filter).await? {
        let state: Option<String> = row.get(0);
        if let Some(slot) = state.and_then(|state| counts.get_mut(&state)) {
            *slot = json!(row.get::<_, i64>(1));
        }
    }
    let open = counts["open"].as_i64().unwrap_or(0);
    let in_progress = counts["in_progress"].as_i64().unwrap_or(0);
    counts.insert("ready_unblocked".into(), json!(open + in_progress));
    let sql = format!(
        "SELECT COUNT(*) FROM tasks WHERE closed_at >= NOW() - INTERVAL '1 day'{}",
        filter.sql()
    );
    let closed = rows(client, &sql, filter).await?;
    let closed_24h = closed.first().map_or(0, |row| row.get::<_, i64>(0));
    counts.insert("closed_24h".into(), json!(closed_24h));
    Ok(Value::Object(counts))
}

async fn sessions(client: &Client, filter: &Filter) -> Result<Value, ()> {
    let mut stats: Map<String, Value> = SESSION_STATUSES
        .iter()
        .map(|status| ((*status).to_owned(), json!(0)))
        .collect();
    let sql = format!(
        "SELECT source, status, COUNT(*) FROM sessions WHERE 1=1{} \
         GROUP BY source, status ORDER BY source, status",
        filter.sql()
    );
    let mut total = 0;
    let mut by_status: Map<String, Value> = Map::new();
    let mut by_source: Map<String, Value> = Map::new();
    for row in rows(client, &sql, filter).await? {
        let source: Option<String> = row.get(0);
        let status: Option<String> = row.get(1);
        let count: i64 = row.get(2);
        total += count;
        let status = status
            .filter(|status| !status.is_empty())
            .unwrap_or_else(|| "unknown".into());
        let tally = by_status.entry(status.clone()).or_insert(json!(0));
        *tally = json!(tally.as_i64().unwrap_or(0) + count);
        let source = source
            .filter(|source| !source.is_empty())
            .unwrap_or_else(|| "unknown".into());
        if let Value::Object(statuses) = by_source.entry(source).or_insert(json!({})) {
            statuses.insert(status, json!(count));
        }
    }
    for (status, count) in by_status {
        if let Some(slot) = stats.get_mut(&status) {
            *slot = count;
        }
    }
    stats.insert("total".into(), json!(total));
    stats.insert("by_source".into(), Value::Object(by_source));
    Ok(Value::Object(stats))
}

async fn memory(client: &Client, filter: &Filter) -> Result<Value, ()> {
    let sql = format!(
        "SELECT memory_type, COUNT(*) FROM memories WHERE 1=1{} GROUP BY memory_type \
         ORDER BY memory_type",
        filter.sql()
    );
    let mut count = 0;
    let mut by_type = Map::new();
    for row in rows(client, &sql, filter).await? {
        let kind: String = row.get(0);
        let n: i64 = row.get(1);
        count += n;
        by_type.insert(kind, json!(n));
    }
    let sql = format!(
        "SELECT COUNT(*) FROM memories WHERE created_at >= NOW() - INTERVAL '1 day'{}",
        filter.sql()
    );
    let recent = rows(client, &sql, filter).await?;
    let recent_count = recent.first().map_or(0, |row| row.get::<_, i64>(0));
    Ok(json!({"count": count, "by_type": by_type, "recent_count": recent_count}))
}

async fn metrics(client: &Client, window: &Window, reach: Reach) -> Result<Value, ()> {
    let mut filter = Filter::default();
    window.apply(&mut filter, "created_at");
    filter.reach(reach);
    let scope = filter.sql();

    let sql = format!(
        "SELECT name, COUNT(*) AS cnt FROM metrics_events WHERE event_type = 'tool_call'{scope} \
         GROUP BY name ORDER BY cnt DESC LIMIT 5"
    );
    let tools = rows(client, &sql, &filter).await?;
    let sql = format!("SELECT COUNT(*) FROM metrics_events WHERE event_type = 'tool_call'{scope}");
    let total_calls = first_count(rows(client, &sql, &filter).await?);
    let top_tools: Vec<Value> = tools
        .iter()
        .map(|row| json!({"name": row.get::<_, String>(0), "calls": row.get::<_, i64>(1)}))
        .collect();

    let blocks = "event_type = 'rule_eval' AND result = 'block'";
    let sql = format!(
        "SELECT name, COUNT(*) AS blocks FROM metrics_events WHERE {blocks}{scope} \
         GROUP BY name ORDER BY blocks DESC LIMIT 5"
    );
    let rules = rows(client, &sql, &filter).await?;
    let sql = format!("SELECT COUNT(*) FROM metrics_events WHERE {blocks}{scope}");
    let block_count = first_count(rows(client, &sql, &filter).await?);
    let top_rules: Vec<Value> = rules
        .iter()
        .map(|row| json!({"name": row.get::<_, String>(0), "blocks": row.get::<_, i64>(1)}))
        .collect();

    let skills = "event_type IN ('skill_search', 'skill_invoke')";
    let sql = format!(
        "SELECT name, event_type, COUNT(*) AS cnt FROM metrics_events WHERE {skills}{scope} \
         GROUP BY name, event_type ORDER BY cnt DESC LIMIT 5"
    );
    let skill_rows = rows(client, &sql, &filter).await?;
    let sql = format!(
        "SELECT \
           SUM(CASE WHEN event_type = 'skill_search' THEN 1 ELSE 0 END), \
           SUM(CASE WHEN event_type = 'skill_invoke' THEN 1 ELSE 0 END) \
         FROM metrics_events WHERE {skills}{scope}"
    );
    let totals = rows(client, &sql, &filter).await?;
    let (searches, invocations) = totals.first().map_or((0, 0), |row| {
        (
            row.get::<_, Option<i64>>(0).unwrap_or(0),
            row.get::<_, Option<i64>>(1).unwrap_or(0),
        )
    });
    let top_skills: Vec<Value> = skill_rows
        .iter()
        .map(|row| {
            json!({
                "name": row.get::<_, String>(0),
                "type": row.get::<_, String>(1),
                "count": row.get::<_, i64>(2),
            })
        })
        .collect();

    Ok(json!({
        "tools": {"total_calls": total_calls, "unique_tools": top_tools.len(), "top_5": top_tools},
        "rules": {"block_count": block_count, "top_5": top_rules},
        "skills": {
            "total_searches": searches,
            "total_invocations": invocations,
            "top_5": top_skills,
        },
    }))
}

fn first_count(rows: Vec<Row>) -> i64 {
    rows.first().map_or(0, |row| row.get::<_, i64>(0))
}
