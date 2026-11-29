-- One open, unclaimed task in the case project; the close names a reason one character over the
-- limit, so the request is refused before the task is read.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e900a', 'c4c8accb-5d5c-53f2-9e23-7d3aa419d4d2', 'Synthetic long reason task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
