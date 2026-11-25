-- One open, unlabelled task; the close names a closure revision no preview produced.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00ba', '88ff16f4-8fb0-54db-8425-8a36f3aa6873', 'Synthetic closure refusal task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
