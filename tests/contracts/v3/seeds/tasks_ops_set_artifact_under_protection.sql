-- One open, unclaimed task in the case project with no artifact row; the project policy names it
-- as a protected subtree root, and the protected seat sets one artifact field on it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd201', '9537bea2-1e42-5dbd-9376-03357608e8bb', 'Synthetic protected root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
