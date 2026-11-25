-- One open, unclaimed task in the case project with a one-line description; the project policy
-- names it as a protected subtree root, and the protected seat appends a new section to it.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bd501', '2e82cd50-834c-5cdf-9fc1-fd73d2fb53fd', 'Synthetic protected root task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
