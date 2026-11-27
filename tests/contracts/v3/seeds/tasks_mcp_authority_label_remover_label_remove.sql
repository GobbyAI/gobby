-- One open, unclaimed task in the case project carrying the security-review label; the seeded seat
-- holding the label removal capability removes it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, labels, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf301', 'e591d9a3-baa4-56ed-b763-f53fbb701006', 'Synthetic gated label task', 2, 'task', 'pending', 'code', 0, 1, '1', '["security-review"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
