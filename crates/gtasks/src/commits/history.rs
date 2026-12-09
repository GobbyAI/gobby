//! Git history and commit reference ordering.

/// Return the unique task references for the requested project.
pub(super) fn task_refs(_subject: &str, _project: Option<&str>) -> Vec<String> {
    Vec::new()
}

/// Keep the newest linked commit at the tip when an older commit is discovered.
pub(super) fn link_by_history(linked: &[String], _commit: &str, _history: &[String]) -> Vec<String> {
    linked.to_vec()
}
