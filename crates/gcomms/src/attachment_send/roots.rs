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
//!    the requested or the resolved path (one exact-path lookup per ancestor); or the
//!    calling session's `_agent_workspace_dir` / `_agent_workspace_epic_dir` variable.
//!
//! Containment is decided on the fully resolved path, never lexically.

use std::path::PathBuf;

use gobby_core::postgres_pool::Pool;

use super::{NOT_IMPLEMENTED, PathRefusal};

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
    let _ = (pool, scope, file_path);
    Err(PathRefusal::Invalid(NOT_IMPLEMENTED.to_owned()))
}
