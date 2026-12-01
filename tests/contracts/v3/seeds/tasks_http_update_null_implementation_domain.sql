-- One open code task with a backend domain; the update sets implementation_domain to null.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, implementation_domain, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1901', 'f55c6881-d87e-5bc5-95c8-5dfc722d39ed', 'Synthetic domain task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', 'backend', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
