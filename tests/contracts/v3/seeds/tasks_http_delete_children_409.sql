-- An open parent with one open child in the case project; the delete names the parent without
-- cascade.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0201', '00e145c4-463c-5a34-b806-11c4850876af', 'Synthetic parent task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0202', '00e145c4-463c-5a34-b806-11c4850876af', 'Synthetic child task', 2, 'task', 'pending', 'docs', 0, 2, '1.2', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0201', '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
