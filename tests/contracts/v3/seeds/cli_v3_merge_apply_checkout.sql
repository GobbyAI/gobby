UPDATE worktrees AS worktree
SET project_id = checkout.project_id, worktree_path = checkout.root_path
FROM project_checkouts AS checkout JOIN projects ON projects.id = checkout.project_id
WHERE worktree.id = 'a3110000-0000-4000-8000-000000000005'
  AND checkout.machine_id = '21000000-0000-4000-8000-000000000002'
  AND projects.name = 'cli_v3_merge_apply_fast_forward';
