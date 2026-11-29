INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT 'd100025a-4000-4f00-8a01-000000000001', c.project_id, c.machine_id, 'trunk', c.root_path, 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c JOIN projects p ON p.id = c.project_id WHERE p.name = 'catalog_src_mcp_predict_conflicts_conflicting_pair';

INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT 'd100025a-4000-4f00-8a01-000000000004', c.project_id, c.machine_id, 'synthetic-incoming', c.root_path || '/synthetic-second', 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c JOIN projects p ON p.id = c.project_id WHERE p.name = 'catalog_src_mcp_predict_conflicts_conflicting_pair';
