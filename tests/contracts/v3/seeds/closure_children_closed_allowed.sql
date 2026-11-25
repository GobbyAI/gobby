-- An open parent carrying the children_closed label, whose one child is closed.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0029', '9955a94f-b884-5563-a5d0-991bf6edd710', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-children_closed"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0072', '9955a94f-b884-5563-a5d0-991bf6edd710', 'Synthetic closed child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0029', '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
