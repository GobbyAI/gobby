-- An open parent carrying the descendants label, with a closed child and a closed grandchild (two descendants).
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0030', '7dc3dfc8-7213-5ff0-8b28-72aa929ba528', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-descendants"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0073', '7dc3dfc8-7213-5ff0-8b28-72aa929ba528', 'Synthetic closed child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0030', '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0074', '7dc3dfc8-7213-5ff0-8b28-72aa929ba528', 'Synthetic closed grandchild', 2, 'task', 'pending', 'code', 0, 3, '1.2.3', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0073', '[]', 'done', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
