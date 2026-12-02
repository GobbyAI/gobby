//! Task detail, session-link and comment reads.
//!
//! Ports `get_task` (`mcp_proxy/tools/tasks/_crud.py:435-470`, `_formatters.py:147-205`),
//! `get_session_tasks` and `get_task_sessions` (`tasks/_session.py:180-240`) and the
//! comment page (`servers/routes/tasks_comment_routes.py:42-71`).

use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

/// Return the `get_task` payload: the brief card, or the full record when `brief` is
/// false. An unresolved reference returns `{"error": <Python message>, "found": false}`.
pub async fn get_task(
    client: &Client,
    reference: &str,
    project: &str,
    brief: bool,
) -> Result<Value, Error> {
    let _ = (client, reference, project, brief);
    Ok(json!({}))
}

/// Return `{"ref", "task_id", "sessions"}` for a resolved task, newest link first.
pub async fn get_task_sessions(client: &Client, task_id: &str) -> Result<Value, Error> {
    let _ = (client, task_id);
    Ok(json!({}))
}

/// Return `{"session_id", "tasks"}` for the explicit resolved session, else the
/// caller's context session, newest link first.
pub async fn get_session_tasks(
    client: &Client,
    explicit: Option<&str>,
    context: Option<&str>,
) -> Result<Value, Error> {
    let _ = (client, explicit, context);
    Ok(json!({}))
}

/// Return one page of a task's comments in creation order as `{"comments", "count", "total"}`.
pub async fn task_comments(
    client: &Client,
    task_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Value, Error> {
    let _ = (client, task_id, limit, offset);
    Ok(json!({}))
}
