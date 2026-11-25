-- An open parent in the case project carrying the children label, with one open child. The daemon
-- has no installed default definition, so the built-in default decides this sessionless close.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0013', 'b88a922b-8960-5ce9-bff0-2ccf0f94b6c3', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-children"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0063', 'b88a922b-8960-5ce9-bff0-2ccf0f94b6c3', 'Synthetic open child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0013', '[]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
