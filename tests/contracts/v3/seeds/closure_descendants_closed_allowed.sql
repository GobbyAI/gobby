-- An open parent carrying the descendants_closed label, with a closed child and a closed grandchild.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0033', '57e2dfcf-fab8-5804-83ff-3ed879e98082', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-descendants_closed"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0078', '57e2dfcf-fab8-5804-83ff-3ed879e98082', 'Synthetic closed child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0033', '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0079', '57e2dfcf-fab8-5804-83ff-3ed879e98082', 'Synthetic closed grandchild', 2, 'task', 'pending', 'code', 0, 3, '1.2.3', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0078', '[]', 'done', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
