/// Whether `$3` is an active checkout of project `$2` on machine `$1`: a worktree, the
/// project's own checkout or a clone. The matched row stays locked for the transaction.
pub(crate) const HOLD_REGISTRATION: &str = "SELECT EXISTS (
        SELECT 1 FROM worktrees WHERE machine_id = $1 AND project_id = $2
          AND worktree_path = $3 AND status = 'active'
        LIMIT 1 FOR SHARE
     ) OR EXISTS (
        SELECT 1 FROM project_checkouts WHERE machine_id = $1 AND project_id = $2
          AND root_path = $3
        LIMIT 1 FOR SHARE
     ) OR EXISTS (
        SELECT 1 FROM clones WHERE machine_id = $1 AND project_id = $2
          AND clone_path = $3 AND status = 'active'
        LIMIT 1 FOR SHARE
     )";
