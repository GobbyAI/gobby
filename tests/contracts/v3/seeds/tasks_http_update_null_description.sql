-- One open task with a description; the update sets description to null.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, description, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1301', '62bca053-740a-5abe-9534-6a29aa2e519f', 'Synthetic described task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', 'Synthetic seeded description', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
