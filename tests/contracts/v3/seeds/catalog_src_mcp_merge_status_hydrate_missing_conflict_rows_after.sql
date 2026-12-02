DELETE FROM merge_conflicts WHERE resolution_id = (SELECT id FROM merge_resolutions WHERE worktree_id = 'd1000218-4000-4f00-8a01-000000000001');
