-- An open parent whose only child is open, in the case project; the delete removes the child, so
-- the parent is left with no open child.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0601', '8068fdba-d0f0-5383-a7c9-091998cd6a88', 'Synthetic vacated parent', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0602', '8068fdba-d0f0-5383-a7c9-091998cd6a88', 'Synthetic only child', 2, 'task', 'pending', 'docs', 0, 2, '1.2', '19c6eaf2-7f5d-4a01-82d4-6f8a0b2c0601', '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
