-- An epic and its child at path 1.2 in the case project; the child is read by the path ref 1.2.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e0801', '56c57bce-572e-5802-86c0-43d5519bb6f9', 'Synthetic dotted parent epic', 1, 'epic', 'pending', 'code', 0, 1, '1', NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e0802', '56c57bce-572e-5802-86c0-43d5519bb6f9', 'Synthetic dotted child task', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e0801', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
