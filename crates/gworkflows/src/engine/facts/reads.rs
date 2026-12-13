use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::route_family::BoxFut;

use crate::engine::observers::Read;

/// External reads used to assemble rule facts.
pub trait FactReads: Send + Sync {
    /// Missing means no absolute checkout root; Unavailable means resolution failed.
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>>;

    /// Missing means no managed worktree row; Unavailable means its lookup failed.
    fn worktree_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>>;

    /// Missing means no managed clone row; Unavailable means its lookup failed.
    fn clone_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>>;

    /// Ok contains every completed Git run, whatever its exit status.
    /// Map an unreachable node or a cwd that is not a directory to SpawnFailed.
    fn git<'a>(
        &'a self,
        cwd: &'a str,
        args: &'a [&'a str],
        timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>>;

    /// Missing means no registered target. Unavailable means its lookup failed.
    fn main_checkout_target<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>>;

    /// Missing means no usable session definition. Unavailable means its lookup failed.
    fn session_has_capability<'a>(
        &'a self,
        session_id: &'a str,
        capability: &'a str,
    ) -> BoxFut<'a, Read<bool>>;

    /// Available includes zero when the session has no active coordination holds.
    /// Unavailable means the lookup failed and counts as no wait.
    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>>;

    /// True when this session has a durable subscription to an active or recoverable run.
    /// Unavailable means the lookup failed and counts as no wait.
    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>>;

    /// True when each task has an active external blocker or a documented escalation.
    /// The host resolves short refs, including bare numbers and `#N` when unique across projects.
    /// Unavailable means the lookup failed and counts as no wait.
    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>>;
}
