-- One open task holding one label; the update sets labels to null.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1501', 'f26b31f4-97c4-5024-bbe1-f72d4b888a7b', 'Synthetic labelled task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '["synthetic-red"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
