UPDATE merge_conflicts
SET status = 'resolved',
    resolved_content = E'<<<<<<< HEAD\n' || E'Synthetic left.\n' || E'=======\n'
                       || E'Synthetic right.\n' || E'>>>>>>> synthetic-incoming\n'
WHERE resolution_id = (
    SELECT id FROM merge_resolutions WHERE worktree_id = 'd1000228-4000-4f00-8a01-000000000001'
);
