//! Admission of one landing attempt: `prepare_closure` for the `task_land` event, with the
//! caller checks around it (`src/gobby/tasks/land_commit.py:374-392,636-681`).

use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::posix_glob::full_match;
use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::envelope_git::Git;
use super::{CloseRefusal, CloseRequest, PreparedClosure, capture, definition, row_error};

/// One attempt's caller, the task version it read, and the candidate's path scope.
pub(crate) struct Admission<'a> {
    pub(crate) task: Uuid,
    pub(crate) session: Uuid,
    pub(crate) machine: Uuid,
    pub(crate) updated_at: Option<DateTime<Utc>>,
    pub(crate) paths: &'a [String],
    pub(crate) facts: Map<String, Value>,
}

/// The snapshot to judge, or `None` when the caller's own installed definition does not let it
/// land this task. The caller has already admitted the session to a task of another project. A
/// task that changed since it was read refuses [`CloseRefusal::Stale`].
pub(crate) async fn admit(
    tx: &Transaction<'_>,
    admission: Admission<'_>,
) -> Result<Option<PreparedClosure>, CloseRefusal> {
    let Admission {
        task,
        session,
        machine,
        updated_at,
        paths,
        facts,
    } = admission;
    let current: bool = tx
        .query_opt(
            "SELECT updated_at IS NOT DISTINCT FROM $2 FROM tasks WHERE id = $1
             FOR NO KEY UPDATE",
            &[&task, &updated_at],
        )
        .await?
        .ok_or_else(|| CloseRefusal::NotFound(task.to_string()))?
        .try_get(0)
        .map_err(row_error)?;
    if !current {
        return Err(CloseRefusal::Stale(task.to_string()));
    }
    if !definition::may_land(tx, task, session, machine).await? {
        return Ok(None);
    }
    let request = CloseRequest {
        task_id: task.to_string(),
        session_id: Some(session.to_string()),
        reason: "done".to_owned(),
        facts,
        prospective_commits: None,
        expected_closure_revision: None,
    };
    let capture = capture::Capture {
        landing: true,
        ..capture::Capture::preview(&request, None)
    };
    let mut prepared = capture::capture(tx, &capture).await?;
    // The captured definition decides, under the capture's locks.
    if !definition::agent_may_land(tx, task, session, &prepared.agent).await? {
        return Ok(None);
    }
    prepared.snapshot.facts.insert(
        "integration_path_grant".to_owned(),
        json!(covers(&prepared.agent, paths)),
    );
    Ok(Some(prepared))
}

/// `covers_direct_integration_paths` (`src/gobby/workflows/agent_models.py:436-446`).
fn covers(agent: &Value, paths: &[String]) -> bool {
    let globs: Vec<&str> = agent["direct_integration_commit_paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    definition::holds(agent, "direct_integration_commit")
        && !paths.is_empty()
        && paths
            .iter()
            .all(|path| globs.iter().any(|glob| full_match(path, glob)))
}

/// `verify_landing_transform` for the reviewed commit, the integration base, the version source
/// and the bump.
pub(crate) async fn version_transform(git: &DaemonGit, root: &Path, commits: [&str; 4]) -> bool {
    let repo = Git { backend: git, root };
    super::version_receipts::transform(&repo, commits)
        .await
        .is_some()
}
