-- One open task #1 in the case project: the seat's pre-tool-use names close_task on it, with the
-- block guard unset.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('6c5004f6-37f9-560f-b534-3a347a729353', 'f5bfd4b9-818f-50c6-8591-15f2731c133a', 'Synthetic open task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
