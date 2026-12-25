//! Path admission for an attachment a caller names: Python's checks in `send_attachment`
//! (`src/gobby/mcp_proxy/tools/communications.py`), in their order, then a held open of the
//! caller's own spelling.
//!
//! 1. The path is expanded and made absolute against the process's working directory and
//!    `HOME` ([`super::expand_requested`]). Any `..` component in it is refused as not a file
//!    (L10). It is then resolved strictly ([`super::resolve_strict`]). A failure answers
//!    [`super::failure_text`], which names no path (L11).
//! 2. The resolved path must be a regular file.
//! 3. The call's project must have a checkout on this machine (`project_checkouts`).
//! 4. The resolved path must lie under one root, each resolved strictly: the checkout; a
//!    worktree of the project on this machine, active or stale, registered at an ancestor of
//!    the requested or the resolved path (one exact-path match per ancestor); or the
//!    calling session's `_agent_workspace_dir` / `_agent_workspace_epic_dir` variable.
//! 5. The request must be spelled under the matched root, as its expanded text or its strict
//!    resolution, or as one of those two's parent joined with the other's leaf when that
//!    resolves to the root (L17); a request spelled elsewhere (a link outside that points in)
//!    is outside the workspace (L9).
//!
//! Resolution decides which root authorizes the request, never which inode is read:
//! [`open_admitted`] walks the caller's own components from the held root without following
//! any link (L9, L12), so a symlink anywhere below the root is refused as not a file. Every
//! lookup failure answers [`PathRefusal::Store`]: no driver text reaches the caller.
//!
//! Deployment precondition (L12): no untrusted principal can rename or replace an authorized
//! root or any of its ancestors. The kernel resolves the root's ancestors when it is opened.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::PathRefusal;
use super::paths::{ProcessBase, errno_text, failure_text, resolve_strict, strict_root};
use crate::inbound::files::{AdmittedFile, AttachmentError};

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

/// An admitted request: the authorizing root's strict resolution, and the caller's own
/// components below it, which [`open_admitted`] walks without following links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedPath {
    root: PathBuf,
    components: PathBuf,
}

impl AdmittedPath {
    /// The last component the caller spelled.
    pub fn file_name(&self) -> Option<&OsStr> {
        self.components.file_name()
    }
}

/// The request `file_path` names, when Python's checks admit it and it is spelled under the
/// root that authorizes it.
pub async fn admit_attachment_path(
    pool: &Pool,
    scope: &AttachmentScope<'_>,
    file_path: &str,
) -> Result<AdmittedPath, PathRefusal> {
    let base = ProcessBase::current();
    let (requested, resolved) = resolve_caller_path(&base, file_path)?;
    let under = |root: &Path| admitted_under(&base, &requested, &resolved, root);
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
    if let Some(admitted) = under(Path::new(&checkout))? {
        return Ok(admitted);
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
        if row_project == Some(project)
            && live
            && let Some(admitted) = under(Path::new(&path))?
        {
            return Ok(admitted);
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
    let folders = WORKSPACE_VARIABLES.iter().filter_map(|key| {
        variables
            .as_ref()?
            .get(key)
            .and_then(Value::as_str)
            .filter(|folder| !folder.is_empty())
    });
    for folder in folders {
        if let Some(admitted) = under(Path::new(folder))? {
            return Ok(admitted);
        }
    }
    Err(PathRefusal::OutsideWorkspace)
}

/// The admitted file's bytes, at most `cap`: the caller's components walked from the held
/// root through held directory handles, none followed if it is a link, the leaf required to
/// be a regular file on its own handle ([`AdmittedFile::open`]), all on a blocking thread. A
/// walk refusal is not a file; more than `cap` bytes is [`PathRefusal::TooLarge`]; a failed
/// read answers its errno alone (no path), else [`PathRefusal::Unavailable`], as does a read
/// that could not run.
pub async fn open_admitted(admitted: AdmittedPath, cap: u64) -> Result<Vec<u8>, PathRefusal> {
    tokio::task::spawn_blocking(move || {
        let leaf = admitted.root.join(&admitted.components);
        let file = AdmittedFile::open(&admitted.root, &leaf).map_err(|_| PathRefusal::NotAFile)?;
        file.read(cap).map_err(|error| match error {
            AttachmentError::Refused => PathRefusal::TooLarge(cap),
            AttachmentError::Failed(Some(errno)) => PathRefusal::Invalid(errno_text(errno)),
            AttachmentError::Failed(None) => PathRefusal::Unavailable,
        })
    })
    .await
    .unwrap_or(Err(PathRefusal::Unavailable))
}

/// Steps 1 and 2: the requested path (expanded and absolute, with no `..` component) and the
/// regular file it resolves to.
fn resolve_caller_path(
    base: &ProcessBase,
    file_path: &str,
) -> Result<(PathBuf, PathBuf), PathRefusal> {
    let requested = base
        .expand(file_path)
        .map_err(|failure| PathRefusal::Invalid(failure_text(&failure)))?;
    // L10: a traversed component is never discarded unvalidated, so none is admitted.
    if requested
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(PathRefusal::NotAFile);
    }
    let resolved = resolve_strict(&requested)
        .map_err(|failure| PathRefusal::Invalid(failure_text(&failure)))?;
    if !std::fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_file()) {
        return Err(PathRefusal::NotAFile);
    }
    Ok((requested, resolved))
}

/// Steps 4 and 5 for one root: `None` when `resolved` is not under `root`'s strict resolution;
/// the caller's components below it when `requested` is spelled under it; outside the
/// workspace otherwise.
fn admitted_under(
    base: &ProcessBase,
    requested: &Path,
    resolved: &Path,
    root: &Path,
) -> Result<Option<AdmittedPath>, PathRefusal> {
    let Some((expanded, strict)) = strict_root(base, root) else {
        return Ok(None);
    };
    if !resolved.starts_with(&strict) {
        return Ok(None);
    }
    // The shallowest boundary keeps the most components for the no-follow walk.
    let components = root_spellings(&expanded, &strict)
        .iter()
        .filter_map(|spelling| requested.strip_prefix(spelling).ok())
        .max_by_key(|components| components.components().count())
        .ok_or(PathRefusal::OutsideWorkspace)?;
    if components.as_os_str().is_empty() {
        return Err(PathRefusal::NotAFile);
    }
    Ok(Some(AdmittedPath {
        root: strict,
        components: components.to_path_buf(),
    }))
}

/// L17: the spellings a request may start with, all taken from the configured root and none
/// from the request: the expanded root, its strict resolution, and each one's parent joined
/// with the other's leaf (macOS `/var` for `/private/var`), kept only when it resolves
/// strictly to the root itself.
fn root_spellings(expanded: &Path, strict: &Path) -> Vec<PathBuf> {
    let mut spellings = vec![expanded.to_path_buf(), strict.to_path_buf()];
    let crossed = [
        (expanded.parent(), strict.file_name()),
        (strict.parent(), expanded.file_name()),
    ];
    for (parent, leaf) in crossed {
        if let (Some(parent), Some(leaf)) = (parent, leaf) {
            let alias = parent.join(leaf);
            if resolve_strict(&alias).is_ok_and(|target| target == strict) {
                spellings.push(alias);
            }
        }
    }
    spellings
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
