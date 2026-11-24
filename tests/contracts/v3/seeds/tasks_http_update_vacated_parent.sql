-- An open parent whose only child is open, and a second open root; the update moves the child to
-- the second root, so the old parent is left with no open child.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1201', '9ae9ee7a-de57-5660-8f8b-4f954496e30e', 'Synthetic vacated parent', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1202', '9ae9ee7a-de57-5660-8f8b-4f954496e30e', 'Synthetic only child', 2, 'task', 'pending', 'docs', 0, 2, '1.2', '08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1201', '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b1203', '9ae9ee7a-de57-5660-8f8b-4f954496e30e', 'Synthetic receiving parent', 2, 'task', 'pending', 'docs', 0, 3, '3', NULL, '[]', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
