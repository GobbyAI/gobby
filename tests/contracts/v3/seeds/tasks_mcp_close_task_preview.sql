-- One open, unclaimed task in the case project with no gated label; the seeded closer previews
-- closing it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5d01', '5d163bc2-4833-55f8-87a2-3a9fdd56b4d4', 'Synthetic previewed task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
