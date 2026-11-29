UPDATE merge_resolutions SET source_branch = 'synthetic-incoming', target_branch = 'trunk' WHERE worktree_id = 'd1000236-4000-4f00-8a01-000000000001';
UPDATE merge_conflicts SET status = 'resolved', resolved_content = 'Synthetic combined content.
' WHERE resolution_id = (SELECT id FROM merge_resolutions WHERE worktree_id = 'd1000236-4000-4f00-8a01-000000000001');
