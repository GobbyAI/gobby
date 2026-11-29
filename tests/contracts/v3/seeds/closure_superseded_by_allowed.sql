-- An open task carrying the superseded_by label; the close names no successor.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0027', '8bc9b520-6dca-5967-be44-af8933f6e92b', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-superseded_by"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
