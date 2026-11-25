-- One open, unclaimed task in the case project with no artifact row; the seeded writer sets the
-- worktree pair and its base commit in one call.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a71', '377f827c-b59b-5a0a-992d-14cd5b4dccd7', 'Synthetic isolated task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
