-- One open task in the case project carrying the policy-availability label; the daemon group's one
-- installed writer is readable, so the policy is available and the close is allowed.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0003', '892e6b33-8ef9-58f8-bebe-bbfd1d26bd38', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-project_policy_available"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
