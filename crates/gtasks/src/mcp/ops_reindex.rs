//! The dormant `gobby-tasks-ops` `reindex_tasks` (`mcp_proxy/tools/tasks/_search.py:183-205`).
//!
//! Python's search backend keeps no index to rebuild: the tool resolves the project filter,
//! where an unknown project is the answer, then reports `BM25SearchBackend.get_stats`
//! (`search/keyword.py:190-205`), the row count of the whole `tasks` table, or 0 when the
//! count fails. The message always says 0 because Python reads an `item_count` key those
//! stats never carry.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::{Arguments, pool_failure, read_tool, recorded, scope};

recorded!(ReindexTasks, REINDEX_TASKS_SCHEMA);

const REINDEX_TASKS_DESCRIPTION: &str =
    "Force rebuild of the task search index. Use after bulk operations or if search seems stale.";
const REINDEX_TASKS_BRIEF: &str = "Force rebuild of the task search index.";
const REINDEX_TASKS_SCHEMA: &str = r#"{"type":"object","properties":{"all_projects":{"type":"boolean","description":"If true, reindex all projects instead of just the current project","default":false},"project":{"type":"string","description":"Filter by project name or UUID (e.g., '_personal')","default":null}}}"#;

/// `reindex_tasks`, marked read-only: it only counts rows.
pub(super) fn tools(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![read_tool::<ReindexTasks, _, _>(
        pool,
        "reindex_tasks",
        REINDEX_TASKS_DESCRIPTION,
        REINDEX_TASKS_BRIEF,
        reindex_tasks,
    )]
}

async fn reindex_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<ReindexTasks>,
) -> Result<Value, ToolError> {
    let named = arguments
        .str("project")
        .is_some_and(|text| !text.is_empty());
    let client = match pool.get().await {
        Ok(client) => client,
        // Python reaches the database before the count only to resolve a named project.
        Err(error) if named => return Err(pool_failure(error)),
        Err(_) => return Ok(answer(0)),
    };
    // The resolved project is unused: Python resolves it only for the refusal.
    if let Err(error) = scope::project_filter(&client, &context, &arguments).await? {
        return Ok(json!({"error": error}));
    }
    // Python's `get_stats` answers 0 for any failing count.
    let count = client
        .query_one("SELECT count(*) FROM tasks", &[])
        .await
        .ok()
        .and_then(|row| row.try_get::<_, i64>(0).ok())
        .unwrap_or(0);
    Ok(answer(count))
}

fn answer(count: i64) -> Value {
    json!({
        "message": "Search index rebuilt with 0 tasks",
        "stats": {
            "backend_type": "pg_search_bm25",
            "table": "tasks",
            "document_count": count,
            "fitted": true,
        },
    })
}
