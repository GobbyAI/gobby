-- Two open, unclaimed leaf tasks in the case project at different priorities; the higher one
-- is suggested and the other is its alternative.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cf1', 'da5768aa-fdab-52ab-83a0-a11818c9e9d9', 'Synthetic low priority task', 3, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cf2', 'da5768aa-fdab-52ab-83a0-a11818c9e9d9', 'Synthetic high priority task', 1, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
