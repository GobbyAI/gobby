-- Two worktree rows and one clone row of the case project.
INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT '12c1e484-76b0-5951-9c8e-1704ed44fa9e', c.project_id, c.machine_id, NULL, 'synthetic-side', c.root_path || '-worktree-one', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = '91b13e37-1fa6-5914-b51c-a9930acb52a4';
INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT 'ff177a05-a803-5c5e-89a8-30d6c3f23047', c.project_id, c.machine_id, NULL, 'feature/slash', c.root_path || '-worktree-two', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = '91b13e37-1fa6-5914-b51c-a9930acb52a4';
INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, base_branch, status, created_at, updated_at)
SELECT '2967b017-7355-5267-a614-fee39ab0581b', c.project_id, c.machine_id, 'synthetic-side', c.root_path || '-clone-one', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c WHERE c.project_id = '91b13e37-1fa6-5914-b51c-a9930acb52a4';
