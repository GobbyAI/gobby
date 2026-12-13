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
}
