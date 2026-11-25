-- One task in the case project, so the only reason the comment read is refused is limit=501.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e1801', 'a424d52c-9d81-5949-b00d-66df779f4f8b', 'Synthetic over-limit task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
