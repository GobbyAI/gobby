-- One open task in the case project carrying the policy-availability label; the daemon group's one
-- writer has a custom source, so the reader fails closed and the policy is unavailable.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0004', '0c495fe3-099a-5b65-8496-568e32fea2e2', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-project_policy_available"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
