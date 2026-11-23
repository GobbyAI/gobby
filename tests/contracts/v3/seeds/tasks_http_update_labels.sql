-- One open task in the case project holding one label; the update replaces the whole list.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0201', '7a3c23a3-fa66-5f77-9ff0-8032948c879b', 'Synthetic labelled task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '["synthetic-red"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
