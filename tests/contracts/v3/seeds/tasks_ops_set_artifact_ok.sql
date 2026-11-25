-- One open, unclaimed task in the case project with no artifact row; the seeded writer sets one
-- artifact field, which creates the row.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a51', '44c9e2f8-caf0-52e3-b356-3769b49c5bd0', 'Synthetic planned task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
