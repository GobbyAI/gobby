-- An open task carrying the superseded_by label, and a second task (#2) that the close names as its successor.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0026', '6a6e2b1f-b9f8-54d5-a208-750a1ef44c96', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-superseded_by"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0070', '6a6e2b1f-b9f8-54d5-a208-750a1ef44c96', 'Synthetic successor task', 2, 'task', 'pending', 'code', 0, 2, '2', NULL, '[]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
