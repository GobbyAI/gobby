//! A team's tree: epic and leaf naming, and the checkout effects admission drives through owners.

use super::BoxFut;
use super::records::{TaskFacts, TeamBinding};

/// A worktree row's fields admission reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeFacts {
    pub id: String,
    pub project_id: String,
    pub task_id: Option<String>,
    pub branch_name: String,
    pub base_branch: Option<String>,
    pub worktree_path: String,
    /// Python's `tree_is_live`: status active, or merged while its open task's team keeps
    /// working, and the directory exists.
    pub live: bool,
}

/// The main checkout's attached path and branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutTarget {
    pub path: String,
    pub branch: String,
}

/// A checkout effect's failure. Its text is internal and never reaches a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEffectFailure {
    pub internal: String,
}

/// Why an adopted tree could not be repaired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepairFailure {
    /// The epic branch has no head to base a markerless tree on.
    NoBaseHead,
    Failed(TreeEffectFailure),
}

/// What a new team tree is cut from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeCreate {
    pub task_id: String,
    pub branch: String,
    pub base_branch: String,
    pub project_id: String,
    pub main_path: String,
    pub provider: String,
    pub parent_session_id: String,
    /// The epic or leaf directory; None lets the owner name a single team's tree.
    pub directory: Option<String>,
}

/// The tree the owner created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedTree {
    pub worktree_id: Option<String>,
    pub branch: String,
    pub path: String,
}

/// The checkout effects admission runs. Owners: B0-CLOSE (target), AG-4 (create, adopt, repair),
/// RULE-N1 (branch read), the code index gateway (pin).
pub trait TeamTreeEffects: Send + Sync {
    /// The main checkout's attached path and branch; None when it is detached.
    fn main_checkout_target<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<CheckoutTarget>, TreeEffectFailure>>;

    /// The branch a tree for `task` takes: `explicit` sanitized, else the task-titled branch.
    fn branch_name(&self, task: &TaskFacts, explicit: Option<&str>) -> String;

    /// Cut the branch and worktree; the owner cleans up after its own failure.
    fn create_tree<'a>(
        &'a self,
        request: &'a TreeCreate,
    ) -> BoxFut<'a, Result<CreatedTree, TreeEffectFailure>>;

    /// Why a pod cannot adopt `tree` on `leaf_branch` from `base_branch`, or None when it can.
    fn adoption_refusal<'a>(
        &'a self,
        tree: &'a TreeFacts,
        base_branch: &'a str,
        leaf_branch: &'a str,
        main_path: &'a str,
    ) -> BoxFut<'a, Option<String>>;

    /// Give an adopted tree its isolation marker, keeping a marker's valid base.
    fn repair_adopted_tree<'a>(
        &'a self,
        main_path: &'a str,
        tree: &'a TreeFacts,
        parent: &'a TeamBinding,
        provider: &'a str,
    ) -> BoxFut<'a, Result<(), RepairFailure>>;

    /// The branch checked out at `path`, or None when Git cannot say.
    fn current_branch<'a>(&'a self, path: &'a str) -> BoxFut<'a, Option<String>>;

    fn dir_exists<'a>(&'a self, path: &'a str) -> BoxFut<'a, bool>;

    /// Pin the tree's code index, best effort.
    fn pin_index<'a>(&'a self, path: &'a str) -> BoxFut<'a, ()>;
}

/// The title slug team trees share: lowercase hyphenated letters and numbers, 40 at most.
pub fn title_slug(_title: &str) -> String {
    // Red: inert until the green.
    String::new()
}

/// An epic team's branch and worktree directory.
pub fn epic_names(_epic_seq: i64, _epic_title: &str) -> (String, String) {
    // Red: inert until the green.
    (String::new(), String::new())
}

/// A leaf pod's branch and worktree directory under its admitted epic.
pub fn leaf_names(_epic_seq: i64, _leaf_seq: i64, _leaf_title: &str) -> (String, String) {
    // Red: inert until the green.
    (String::new(), String::new())
}
