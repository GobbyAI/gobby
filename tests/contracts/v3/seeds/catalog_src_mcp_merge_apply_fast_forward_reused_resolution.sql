INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, base_branch, status, created_at, updated_at)
SELECT 'd1000232-4000-4f00-8a01-000000000001', c.project_id, c.machine_id, 'synthetic-side', c.root_path, 'trunk', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM project_checkouts c JOIN projects p ON p.id = c.project_id WHERE p.name = 'catalog_src_mcp_merge_apply_fast_forward_reused_resolution';

INSERT INTO merge_resolutions (id, worktree_id, source_branch, target_branch, status, tier_used, created_at, updated_at)
VALUES ('d1000232-4000-4f00-8a01-000000000002', 'd1000232-4000-4f00-8a01-000000000001', 'synthetic-side', 'trunk', 'resolved', 'git_auto', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
