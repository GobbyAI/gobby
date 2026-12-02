-- The seeded worktree points at the own-machine sync case's git project, at the checkout the
-- isolated daemon's machine registered for it.
UPDATE worktrees AS worktree
SET worktree_path = checkout.root_path,
    last_activity_at = '2025-01-01T00:00:00Z'
FROM project_checkouts AS checkout JOIN projects ON projects.id = checkout.project_id
WHERE worktree.id = 'a3110000-0000-4000-8000-000000000003'
  AND checkout.machine_id = '21000000-0000-4000-8000-000000000002'
  AND projects.name = 'cli_v3_worktrees_sync_own_machine';
