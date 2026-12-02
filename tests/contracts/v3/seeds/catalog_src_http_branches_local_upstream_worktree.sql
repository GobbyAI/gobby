-- A worktree row on the incoming branch.
INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT '69c83274-18fd-535b-8f80-23ed70f031cd', c.project_id, c.machine_id, NULL, 'incoming', c.root_path || '-incoming', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = 'b92651f9-e854-5cfb-91d4-47336424e3c9';
