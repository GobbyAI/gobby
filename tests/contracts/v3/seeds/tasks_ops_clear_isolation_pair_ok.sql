-- One open, unclaimed task in the case project whose artifact row holds a worktree pair, its base
-- commit and a plan file; the seeded writer clears the worktree family and the plan file stays.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a91', 'a0d194e8-9ea2-5a58-8e61-ffad157db953', 'Synthetic isolated task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_artifacts (task_id, plan_file_path, worktree_path, worktree_id, base_commit_sha, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a91', 'docs/plans/synthetic-plan.md', 'worktrees/synthetic-isolated', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6d03', '370f771a3f7ab6bab858639c83ba753c408b9a05', '2026-01-01T00:00:00Z');
