//! Path admission for an attachment a caller names: Python's checks in `send_attachment`
//! (`src/gobby/mcp_proxy/tools/communications.py`), in their order.
//!
//! 1. The path is expanded and made absolute against the process's working directory and
//!    `HOME` ([`super::expand_requested`]), then resolved strictly ([`super::resolve_strict`]).
//!    A failure answers [`super::caller_failure_text`], which names only a prefix of the
//!    caller's own text (D9), never a resolved, cwd-joined or symlink-target path.
//! 2. The resolved path must be a regular file.
//! 3. The call's project must have a checkout on this machine (`project_checkouts`).
//! 4. The resolved path must lie under one root, each resolved strictly: the checkout; a
//!    worktree of the project on this machine, active or stale, registered at an ancestor of
//!    the requested or the resolved path (one exact-path match per ancestor); or the
//!    calling session's `_agent_workspace_dir` / `_agent_workspace_epic_dir` variable.
//!
//! Containment is decided on the fully resolved path, never lexically. Every lookup failure
//! answers [`PathRefusal::Store`]: no driver text reaches the caller.

use std::path::{Path, PathBuf};

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::PathRefusal;
use super::paths::{ProcessBase, caller_failure_text, resolve_strict, within_from};

/// The worktree statuses whose folders confine an attachment (Python's `WorktreeStatus`
/// `ACTIVE` and `STALE`).
const LIVE_WORKTREE_STATUSES: [&str; 2] = ["active", "stale"];

/// The session variables naming the caller's own agent workspace folders (Python's
/// `agent_workspace_write_dirs`).
const WORKSPACE_VARIABLES: [&str; 2] = ["_agent_workspace_dir", "_agent_workspace_epic_dir"];

/// Who asks and where: the local machine, the call's project and the calling session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentScope<'a> {
    /// This machine's id, as Python's `require_machine_id()` gives it.
    pub machine_id: &'a str,
    /// The call's project ([`gobby_core::mcp::ToolContext::project_id`]).
    pub project_id: Option<&'a str>,
    /// The calling session ([`gobby_core::mcp::ToolContext::session_id`]).
    pub caller: Option<&'a str>,
}

/// The resolved file `file_path` names, when Python's checks admit it.
pub async fn admit_attachment_path(
    pool: &Pool,
    scope: &AttachmentScope<'_>,
    file_path: &str,
) -> Result<PathBuf, PathRefusal> {
    let base = ProcessBase::current();
    let (requested, resolved) = resolve_caller_path(&base, file_path)?;
    // No project, or one that is no id, has no checkout row.
    let (Some(project), Ok(machine)) = (
        scope.project_id.and_then(|id| Uuid::parse_str(id).ok()),
        Uuid::parse_str(scope.machine_id),
    ) else {
        return Err(PathRefusal::WorkspaceUnavailable);
    };
    let client = pool.get().await.map_err(|_| PathRefusal::Store)?;
    let checkout = client
        .query_opt(
            "SELECT root_path FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
            &[&machine, &project],
        )
        .await
        .map_err(|_| PathRefusal::Store)?
        .map(|row| row.try_get::<_, String>(0))
        .transpose()
        .map_err(|_| PathRefusal::Store)?;
    let Some(checkout) = checkout.filter(|root| !root.is_empty()) else {
        return Err(PathRefusal::WorkspaceUnavailable);
    };
    if within_from(&base, &resolved, Path::new(&checkout)) {
        return Ok(resolved);
    }

    let ancestors = ancestor_texts(&requested, &resolved);
    let rows = client
        .query(
            "SELECT worktree_path, project_id, status FROM worktrees \
             WHERE machine_id = $1 AND worktree_path = ANY($2)",
            &[&machine, &ancestors],
        )
        .await
        .map_err(|_| PathRefusal::Store)?;
    for row in rows {
        let (Ok(path), Ok(row_project), Ok(status)) = (
            row.try_get::<_, String>(0),
            row.try_get::<_, Option<Uuid>>(1),
            row.try_get::<_, Option<String>>(2),
        ) else {
            return Err(PathRefusal::Store);
        };
        let live = status
            .as_deref()
            .is_some_and(|status| LIVE_WORKTREE_STATUSES.contains(&status));
        if row_project == Some(project) && live && within_from(&base, &resolved, Path::new(&path)) {
            return Ok(resolved);
        }
    }

    let Some(caller) = scope.caller.and_then(|id| Uuid::parse_str(id).ok()) else {
        return Err(PathRefusal::OutsideWorkspace);
    };
    let variables = client
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&caller],
        )
        .await
        .map_err(|_| PathRefusal::Store)?
        .map(|row| row.try_get::<_, Option<Value>>(0))
        .transpose()
        .map_err(|_| PathRefusal::Store)?
        .flatten();
    let admitted = variables.as_ref().is_some_and(|variables| {
        WORKSPACE_VARIABLES.iter().any(|key| {
            variables
                .get(key)
                .and_then(Value::as_str)
                .filter(|folder| !folder.is_empty())
                .is_some_and(|folder| within_from(&base, &resolved, Path::new(folder)))
        })
    });
    if admitted {
        Ok(resolved)
    } else {
        Err(PathRefusal::OutsideWorkspace)
    }
}

/// Steps 1 and 2: the requested path (expanded and absolute) and the regular file it resolves
/// to.
fn resolve_caller_path(
    base: &ProcessBase,
    file_path: &str,
) -> Result<(PathBuf, PathBuf), PathRefusal> {
    let requested = base.expand(file_path).map_err(|failure| {
        PathRefusal::Invalid(caller_failure_text(file_path, Path::new(""), &failure))
    })?;
    let resolved = resolve_strict(&requested).map_err(|failure| {
        PathRefusal::Invalid(caller_failure_text(file_path, &requested, &failure))
    })?;
    if !std::fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_file()) {
        return Err(PathRefusal::NotAFile);
    }
    Ok((requested, resolved))
}

/// Python's `dict.fromkeys([*requested.parents, *resolved.parents])`, as text.
fn ancestor_texts(requested: &Path, resolved: &Path) -> Vec<String> {
    let mut texts: Vec<String> = Vec::new();
    for path in [requested, resolved] {
        for ancestor in path.ancestors().skip(1) {
            if let Some(text) = ancestor.to_str()
                && !text.is_empty()
                && !texts.iter().any(|seen| seen == text)
            {
                texts.push(text.to_owned());
            }
        }
    }
    texts
}
