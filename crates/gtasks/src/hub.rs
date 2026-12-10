use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

use crate::{model::task_projections, query::projected_state};

pub async fn list_cross_project_tasks(client: &Client, limit: i64) -> Value {
    list_cross_project_tasks_by_state(client, None, limit).await
}

pub async fn list_cross_project_tasks_by_state(
    client: &Client,
    state: Option<&str>,
    limit: i64,
) -> Value {
    match list(client, state, limit).await {
        Ok(rows) => json!({"success": true, "count": rows.len(), "tasks": rows}),
        Err(error) => {
            let message = error
                .as_db_error()
                .map(|error| error.message().to_owned())
                .unwrap_or_else(|| error.to_string());
            json!({"success": false, "error": message})
        }
    }
}

async fn list(client: &Client, state: Option<&str>, limit: i64) -> Result<Vec<Value>, Error> {
    let projected = projected_state();
    let sql = format!(
        "SELECT t.id, t.project_id, t.title, ({projected}) AS projected_state,
        t.task_type, t.priority, t.created_at, t.updated_at, t.claimed_by_session_id,
        t.closed_at, t.closed_reason, t.closed_in_session_id, t.closed_commit_sha,
        t.escalated_at, t.escalation_reason, t.hold_state, t.follow_up_at, t.labels,
        t.is_escalated
        FROM tasks t WHERE ($1::text IS NULL OR ({projected}) = $1)
        ORDER BY t.updated_at DESC LIMIT $2"
    );
    client
        .query(&sql, &[&state, &limit])
        .await?
        .iter()
        .map(|row| {
            let (full, _) = task_projections(row)?;
            Ok(json!({
                "id": full["id"],
                "project_id": full["project_id"],
                "title": full["title"],
                "state": full["state"],
                "task_type": full["task_type"],
                "priority": row.try_get::<_, Option<i32>>("priority")?,
                "created_at": full["created_at"],
                "updated_at": full["updated_at"],
            }))
        })
        .collect()
}
