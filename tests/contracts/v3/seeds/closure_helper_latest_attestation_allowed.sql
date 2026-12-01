-- An open task carrying the helper_latest label; the closer records an approved attestation
-- of the rule's kind on it in the next seed step.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00a3', '8487b1f5-8a89-5132-873a-7adc00531ea2', 'Synthetic closure vector task', NULL, 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-helper_latest"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
