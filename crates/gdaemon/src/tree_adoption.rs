//! Lane-local team worktree adoption inspection seam.

/// Recorded facts the adoption policy consumes before inspecting the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionTree {
    pub id: String,
    pub project_id: String,
    pub task_id: Option<String>,
    pub branch_name: String,
    pub base_branch: Option<String>,
    pub worktree_path: String,
    pub status_live: bool,
}

/// Return a refusal reason, or None for a checkout eligible for adoption.
pub async fn adoption_refusal(
    _tree: &AdoptionTree,
    _base_branch: &str,
    _leaf_branch: &str,
    _main_path: &str,
) -> Option<String> {
    Some("red: inert".into())
}
