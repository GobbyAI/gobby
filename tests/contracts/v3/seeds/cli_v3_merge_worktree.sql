DELETE FROM worktrees WHERE id = 'a3110000-0000-4000-8000-000000000005';

INSERT INTO worktrees (id, machine_id, project_id, branch_name, base_branch, worktree_path,
                       status, created_at, updated_at)
SELECT 'a3110000-0000-4000-8000-000000000005', machine_id, project_id,
       'synthetic-merge', 'trunk', root_path,
       'active', '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z'
FROM project_checkouts WHERE machine_id = '21000000-0000-4000-8000-000000000002'
  AND project_id = '00000000-0000-0000-0000-000000000e2e';
