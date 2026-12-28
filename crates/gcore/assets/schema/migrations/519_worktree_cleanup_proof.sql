ALTER TABLE worktrees
    ADD COLUMN cleanup_target_branch text,
    ADD COLUMN base_commit_sha text;
