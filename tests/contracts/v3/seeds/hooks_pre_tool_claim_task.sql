-- One open, unclaimed task #1 in the case project, which the seat's pre-tool envelope names.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('1b609e56-1bc9-5173-b365-7cf00fae236d', '12910d58-ed71-5c29-86bc-6625e052b9f5', 'Synthetic open task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
