//! Operator-only, cross-project counts for the hub tool registry.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use crate::admin::TASK_STATE;

/// Contribute `hub_stats` to the existing hub server in its declaration order.
pub fn family(pool: Arc<Pool>, description: &'static str) -> Box<dyn ToolFamily> {
    Box::new(HubStats { pool, description })
}

struct HubStats {
    pool: Arc<Pool>,
    description: &'static str,
}

impl ToolFamily for HubStats {
    fn server(&self) -> ToolServer {
        let pool = Arc::clone(&self.pool);
        let tool = ToolDefinition::from_input_schema(
            "hub_stats",
            "Get aggregate statistics from the hub database.",
            json!({"type": "object", "properties": {}, "required": []}),
            move |ctx: ToolContext, _: Value| {
                let pool = Arc::clone(&pool);
                async move {
                    if !matches!(
                        ctx.caller,
                        Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. })
                    ) {
                        return Ok(json!({"success": false, "error": "Operator access required"}));
                    }
                    let stats = tokio::time::timeout(Duration::from_secs(5), read(&pool)).await;
                    Ok(match stats {
                        Ok(Some(stats)) => json!({"success": true, "stats": stats}),
                        _ => json!({"success": false, "error": "Hub database unavailable"}),
                    })
                }
            },
        )
        .read_only(true);
        ToolServer::new("gobby-hub", self.description, vec![tool])
    }
}

async fn read(pool: &Pool) -> Option<Value> {
    let client = pool.get().await.ok()?;
    let sql = format!(
        "WITH task_counts AS (
           SELECT {TASK_STATE} AS state, count(*) AS total FROM tasks task GROUP BY state
         ), session_counts AS (
           SELECT status, count(*) AS total FROM sessions WHERE source != 'system' GROUP BY status
         ), projects AS (
           SELECT project_id FROM tasks WHERE project_id IS NOT NULL
           UNION
           SELECT project_id FROM sessions WHERE project_id IS NOT NULL AND source != 'system'
         )
         SELECT jsonb_build_object(
           'project_count', (SELECT count(*) FROM projects),
           'tasks', (SELECT jsonb_build_object('total', COALESCE(sum(total), 0),
                     'by_state', COALESCE(jsonb_object_agg(state, total), '{{}}')) FROM task_counts),
           'sessions', (SELECT jsonb_build_object('total', COALESCE(sum(total), 0),
                        'by_status', COALESCE(jsonb_object_agg(status, total), '{{}}')) FROM session_counts)
         )"
    );
    let row = client.query_one(&sql, &[]).await.ok()?;
    let mut stats: Value = row.try_get(0).ok()?;
    let memories = client
        .query_one("SELECT count(*) FROM memories", &[])
        .await
        .ok()
        .and_then(|row| row.try_get::<_, i64>(0).ok())
        .unwrap_or(0);
    stats["memories"] = json!(memories);
    Some(stats)
}
