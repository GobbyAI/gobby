//! The message, run, project, checkout and session folder reads behind rule conditions, as Python's
//! helpers answer them. The rule pass and the step check run the same reads, each in its own
//! transaction.

use std::path::{Path, PathBuf};

use gobby_agents::messaging::mailbox::{get_in, has_pending_in, pending_count_in};
use gobby_agents::runs::RunRowRead;
use gobby_agents::runs::store::HubRuns;
use gobby_core::deployment::resolve_user_path;
use gobby_core::postgres_pool::Transaction;
use gobby_core::project::read_isolation_marker;
use gobby_tasks::git::lexical_normal;
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{AgentRunRecord, MessageRecord};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::HookRuleHost;
use crate::agent_workspaces::{project_anchor, verified_checkout};
use crate::front_door::admission::agent::LIVE_SESSION_STATUSES;

type Read<T> = Result<T, HelperError>;

fn seam<E>(_: E) -> HelperError {
    HelperError::Seam
}

/// Python hands the id to PostgreSQL, whose refused cast raises.
fn cast(id: &str) -> Read<Uuid> {
    Uuid::parse_str(id).map_err(|_| HelperError::Exception)
}

pub(super) async fn has_pending_messages(txn: &Transaction<'_>, session: &str) -> Read<bool> {
    match Uuid::parse_str(session) {
        Ok(session) => has_pending_in(txn, session).await.map_err(seam),
        Err(_) => Ok(false),
    }
}

pub(super) async fn pending_message_count(txn: &Transaction<'_>, session: &str) -> Read<u64> {
    let Ok(session) = Uuid::parse_str(session) else {
        return Ok(0);
    };
    let count = pending_count_in(txn, session).await.map_err(seam)?;
    u64::try_from(count).map_err(seam)
}

pub(super) async fn message(txn: &Transaction<'_>, id: &str) -> Read<Option<MessageRecord>> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let message = get_in(txn, id).await.map_err(seam)?;
    Ok(message.map(|message| MessageRecord {
        from_session: message.from_session.to_string(),
        to_session: message.to_session.to_string(),
        content: message.content,
    }))
}

pub(super) async fn agent_run(txn: &Transaction<'_>, id: &str) -> Read<Option<AgentRunRecord>> {
    let run = HubRuns.run_row(txn, cast(id)?).await.map_err(seam)?;
    Ok(run.map(|run| AgentRunRecord {
        agent_name: run.agent_name,
        child_session_id: run.child_session_id.map(|id| id.to_string()),
    }))
}

/// The project folder holding `path` and its metadata: the nearest `.gobby/project.json`, or
/// nothing when that file is not an object.
pub(crate) fn enclosing_project(path: &Path) -> Option<(PathBuf, Map<String, Value>)> {
    let resolved = resolve_user_path(path);
    let root = resolved
        .ancestors()
        .find(|folder| folder.join(".gobby/project.json").exists())?;
    let metadata = std::fs::read(root.join(".gobby/project.json")).ok()?;
    match serde_json::from_slice(&metadata).ok()? {
        Value::Object(metadata) => Some((root.to_owned(), metadata)),
        _ => None,
    }
}

/// `get_project_context(path)` (utils/project_context.py:89-140, :361-368).
pub(super) async fn project_context(path: &str) -> Read<Option<Map<String, Value>>> {
    let path = PathBuf::from(path);
    tokio::task::spawn_blocking(move || {
        let (root, context) = enclosing_project(&path)?;
        Some(project_context_fields(&root, context))
    })
    .await
    .map_err(seam)
}

pub(super) fn project_context_fields(
    root: &Path,
    mut context: Map<String, Value>,
) -> Map<String, Value> {
    context.insert("project_path".into(), json!(root));
    // Only the sidecar names a parent; keys tracked in the project file do not.
    context.remove("parent_project_path");
    context.remove("parent_project_id");
    if let Some(marker) = read_isolation_marker(root)
        && let (Some(parent), Some(id)) = (marker.parent_project_path, marker.parent_project_id)
    {
        context.insert("parent_project_path".into(), json!(parent));
        context.insert("parent_project_id".into(), json!(id));
        if let Some(pin) = marker.pin {
            context.insert("base_commit".into(), json!(pin.base_commit));
            context.insert(
                "ancestor_checkout_path".into(),
                json!(pin.ancestor_checkout_path),
            );
            context.insert(
                "ancestor_checkout_identity".into(),
                json!(pin.ancestor_checkout_identity),
            );
        }
    }
    context
}

/// `assigned_run_checkout` (agents/agent_workspaces.py:183, storage/worktrees.py:279).
pub(super) async fn assigned_run_checkout(
    txn: &Transaction<'_>,
    session: &str,
    host: &HookRuleHost,
) -> Read<Option<String>> {
    let row = txn
        .query_opt(
            "SELECT w.worktree_path FROM sessions s
             JOIN agent_runs r ON r.id = s.agent_run_id AND r.child_session_id = s.id
             JOIN worktrees w ON w.id = r.worktree_id
             WHERE s.id = $1 AND s.machine_id = $2
               AND r.machine_id = s.machine_id AND w.machine_id = s.machine_id
               AND w.project_id = s.project_id
               AND w.workspace_role = 'task' AND w.status = 'active'
               AND w.task_id IS NOT NULL AND (r.task_id IS NULL OR r.task_id = w.task_id)",
            &[&cast(session)?, &host.machine],
        )
        .await
        .map_err(seam)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let path: String = row.try_get(0).map_err(seam)?;
    let checked = PathBuf::from(&path);
    let checkout = tokio::task::spawn_blocking(move || verified_checkout(checked))
        .await
        .map_err(seam)?;
    // Python answers none for a checkout that the filesystem or Git does not confirm, a failed
    // Git call included.
    Ok(matches!(checkout, Ok(Some(_))).then_some(path))
}

/// `predecessor_folder_readable` (agents/agent_workspaces.py:100-146).
pub(super) async fn predecessor_folder_readable(
    txn: &Transaction<'_>,
    caller: &str,
    folder: &str,
    host: &HookRuleHost,
) -> Read<bool> {
    let row = txn
        .query_opt(
            "SELECT s.project_id, s.seq_num::bigint, v.variables ->> '_agent_type',
                    v.variables ->> '_agent_workspace_persistent'
             FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id
             WHERE s.id = $1",
            &[&cast(caller)?],
        )
        .await
        .map_err(seam)?;
    let Some(row) = row else {
        return Ok(false);
    };
    let project: Uuid = row.try_get(0).map_err(seam)?;
    let sequence: Option<i64> = row.try_get(1).map_err(seam)?;
    let definition: Option<String> = row.try_get(2).map_err(seam)?;
    let persistent: Option<String> = row.try_get(3).map_err(seam)?;
    let (Some(sequence), Some(definition), Some("true")) =
        (sequence, definition, persistent.as_deref())
    else {
        return Ok(false);
    };
    if definition.is_empty() {
        return Ok(false);
    }
    // Writes the project's ownership receipt when its folder does not exist yet, as Python does.
    let Some(anchor) = project_anchor(txn, &host.workspaces, project)
        .await
        .map_err(seam)?
    else {
        return Ok(false);
    };
    // Python keeps exactly two leading slashes, which never fall under the anchor.
    if folder.starts_with("//") && !folder.starts_with("///") {
        return Ok(false);
    }
    let path = lexical_normal(Path::new(folder));
    let Ok(relative) = path.strip_prefix(&anchor) else {
        return Ok(false);
    };
    let mut parts = relative.iter().map(|part| part.to_str());
    let (Some(Some(role)), Some(Some(name)), None) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(false);
    };
    if role != definition {
        return Ok(false);
    }
    if name == "history" {
        return match std::fs::symlink_metadata(&path) {
            Ok(found) => Ok(!found.is_symlink()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(seam(error)),
        };
    }
    let earlier = name
        .strip_prefix("session-")
        .filter(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|number| number.parse::<i64>().ok())
        .is_some_and(|number| number < sequence);
    if !earlier {
        return Ok(false);
    }
    let holder = txn
        .query_opt(
            "SELECT 1 FROM sessions s JOIN session_variables v ON v.session_id = s.id
             WHERE s.project_id = $1 AND s.status = ANY($2)
               AND v.variables ->> '_agent_workspace_dir' = $3 LIMIT 1",
            &[
                &project,
                &&LIVE_SESSION_STATUSES[..],
                &path.to_str().ok_or(HelperError::Exception)?,
            ],
        )
        .await
        .map_err(seam)?;
    Ok(holder.is_none())
}
