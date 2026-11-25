-- An open parent carrying the helper_all label, whose one child is closed.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00ae', '891d789b-c46c-5b4b-98a2-4bae8d761ade', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-helper_all"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00c2', '891d789b-c46c-5b4b-98a2-4bae8d761ade', 'Synthetic closed child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b00ae', '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
