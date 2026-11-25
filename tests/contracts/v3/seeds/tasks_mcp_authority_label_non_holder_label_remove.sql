-- One open, unclaimed task in the case project carrying the security-review label; the seeded plain
-- seat, which holds no label removal capability, tries to remove it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, labels, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf401', '7e471341-51b7-57c6-89de-bafe622fa00d', 'Synthetic gated label task', 2, 'task', 'pending', 'code', 0, 1, '1', '["security-review"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
