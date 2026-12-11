//! The Sessions contribution to the `gobby-hub` server, ported from Python's
//! `mcp_proxy/tools/hub.py`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::mcp::{integer, twenty};
use crate::model::isoformat;
use crate::readonly_query::error_text;

const RECENT_SESSIONS: &str = "
    SELECT id, project_id, source, status, machine_id, created_at, updated_at
    FROM sessions
    WHERE source != 'system'
    ORDER BY created_at DESC
    LIMIT $1";

pub struct HubSessions {
    pool: Arc<Pool>,
}

impl HubSessions {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("required" = []))]
struct ListCrossProjectSessionsArgs {
    #[serde(default = "twenty")]
    #[schemars(schema_with = "integer")]
    limit: i64,
}

impl ToolFamily for HubSessions {
    fn server(&self) -> ToolServer {
        let pool = Arc::clone(&self.pool);
        ToolServer::new(
            "gobby-hub",
            "Hub (cross-project) queries and system info - get_machine_id, list_all_projects (for cross-project task creation), list_cross_project_tasks, list_cross_project_sessions, hub_stats",
            vec![
                ToolDefinition::new(
                    "list_cross_project_sessions",
                    "List recent sessions across all projects in the hub database.",
                    move |_: ToolContext, args: ListCrossProjectSessionsArgs| {
                        list_cross_project_sessions(Arc::clone(&pool), args.limit)
                    },
                )
                .read_only(true),
            ],
        )
    }
}

/// Python answers every failure in its own envelope, so no tool error leaves here.
async fn list_cross_project_sessions(pool: Arc<Pool>, limit: i64) -> Result<Value, ToolError> {
    let sessions = pool
        .transaction(None, async |tx| {
            tx.query(RECENT_SESSIONS, &[&limit])
                .await?
                .iter()
                .map(session)
                .collect::<Result<Vec<Value>, RowError>>()
                .map_err(TransactionError::from)
        })
        .await;
    Ok(match sessions {
        Ok(sessions) => json!({"success": true, "count": sessions.len(), "sessions": sessions}),
        Err(TransactionError::Server(error)) => {
            json!({"success": false, "error": error_text(&error, None)})
        }
        Err(error) => json!({"success": false, "error": error.to_string()}),
    })
}

fn session(row: &tokio_postgres::Row) -> Result<Value, RowError> {
    Ok(json!({
        "id": row.try_get::<_, Uuid>(0)?,
        "project_id": row.try_get::<_, Uuid>(1)?,
        "source": row.try_get::<_, String>(2)?,
        "status": row.try_get::<_, Option<String>>(3)?,
        "machine_id": row.try_get::<_, Uuid>(4)?,
        "created_at": isoformat(&row.try_get::<_, DateTime<Utc>>(5)?),
        "updated_at": isoformat(&row.try_get::<_, DateTime<Utc>>(6)?),
    }))
}
