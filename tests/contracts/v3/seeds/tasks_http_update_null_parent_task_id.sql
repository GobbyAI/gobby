-- A parent with two open children; the update sets one child's parent_task_id to null, and the
-- other child is still open under the parent after the update.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1601', 'e5680d2e-e247-51db-a1a5-b56d68e25684', 'Synthetic former parent', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1602', 'e5680d2e-e247-51db-a1a5-b56d68e25684', 'Synthetic detached child', 2, 'task', 'pending', 'docs', 0, 2, '1.2', '08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1601', '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1603', 'e5680d2e-e247-51db-a1a5-b56d68e25684', 'Synthetic remaining child', 2, 'task', 'pending', 'docs', 0, 3, '1.3', '08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1601', '[]', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
