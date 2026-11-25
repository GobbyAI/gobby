-- One open task #1 in the case project: the synthetic mcp_call rule reads it with get_task.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('7741f139-7cf8-55d2-b0b1-b5c5d2052db2', 'fdc1d3c1-5dc6-5383-8196-f3d38e8afd26', 'Synthetic open task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
