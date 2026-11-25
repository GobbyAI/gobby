-- One open, unclaimed task in the case project; the seeded closer closes it against a closure
-- revision no preview of this task returned.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5d51', '434f38b5-6061-573f-8bc5-c493ee739c3d', 'Synthetic stale revision task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
