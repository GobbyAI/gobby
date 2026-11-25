-- An open parent carrying the helper_any label, with one open child.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00ac', '44185eda-e93a-5f30-be5c-f90e448fa36c', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-helper_any"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00c0', '44185eda-e93a-5f30-be5c-f90e448fa36c', 'Synthetic open child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b00ac', '[]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
