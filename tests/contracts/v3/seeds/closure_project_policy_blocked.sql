-- One open task in the case project carrying the project-policy label; the daemon group's one
-- installed writer gives a policy value that holds the synthetic key, so the close is blocked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0002', '470f9e10-5bb7-5d14-b4fa-a6b843f13137', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-project_policy"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
