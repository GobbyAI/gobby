-- One open task in the case project carrying the project-policy label; the main closure daemon
-- has no policy writer, so the policy fact is empty and available.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0001', '687f94ca-89e3-57ed-a81d-5f95c9017641', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-project_policy"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
