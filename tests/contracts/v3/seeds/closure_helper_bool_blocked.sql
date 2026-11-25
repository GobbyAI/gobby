-- An open task carrying the helper_bool label, with a description.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00a6', 'ad2cd9a0-60c3-51bc-a3b4-43df10c14c13', 'Synthetic closure vector task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-helper_bool"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
