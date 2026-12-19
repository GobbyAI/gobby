//! The worktree lane. Unbound: nothing bound, as the door does today; the lane pair adds the
//! registry, the project hook installer, the index pin and `ports`.

use super::LaneHandles;

/// The worktree lane's owned parts, lent to one admitted delivery.
pub struct WorktreeLane {}

pub fn bind(_handles: &LaneHandles) -> WorktreeLane {
    WorktreeLane {}
}
