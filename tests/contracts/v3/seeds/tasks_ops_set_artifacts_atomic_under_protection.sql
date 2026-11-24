-- One open, unclaimed task in the case project with no artifact row; the project policy names it
-- as a protected subtree root, and the protected seat sets the worktree pair and its base commit
-- in one call.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd301', '26bf707b-507d-5ee1-95d0-e5e5fb485e46', 'Synthetic protected root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
