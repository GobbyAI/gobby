-- A parent and its open child; the update names the child as the parent's parent.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0801', '4508ff1a-6a3e-52b5-bcb2-6eef05b3707d', 'Synthetic ancestor task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0802', '4508ff1a-6a3e-52b5-bcb2-6eef05b3707d', 'Synthetic descendant task', 2, 'task', 'pending', 'docs', 0, 2, '1.2', '08b5d9f1-6e4c-4fa0-b1c3-5e7f9a1b0801', '[]', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
