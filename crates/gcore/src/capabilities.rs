//! Agent capability vocabulary and permission predicates.

pub const ALL_CAPABILITIES: &str = "*";
/// The authority to merge base commits (`base_merge_commits.py:51`).
pub const MERGE_BASE_COMMITS: &str = "merge_base_commits";
pub const ACTIVATE_DAEMON: &str = "activate_daemon";

/// Whether `held` passes a restriction check for `required`; the wildcard passes every one
/// (`workflows/agent_models.py:37-45`). Behavior switches are read literally instead.
pub fn holds_capability(held: &[String], required: &str) -> bool {
    held.iter()
        .any(|capability| capability == required || capability == ALL_CAPABILITIES)
}

/// Whether `held` covers every capability in `required`; the wildcard covers any list
/// (`workflows/agent_models.py:48-51`).
pub fn capabilities_contain(held: &[String], required: &[String]) -> bool {
    held.iter().any(|capability| capability == ALL_CAPABILITIES)
        || required.iter().all(|capability| held.contains(capability))
}
