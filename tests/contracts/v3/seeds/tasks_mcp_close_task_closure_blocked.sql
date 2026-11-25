-- One open code task in the case project carrying the gated label and no implementation
-- attestation; the seeded closer closes it as done.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, labels, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5d61', '55c463a0-2182-5016-a8f9-b9832523a5a4', 'Synthetic gated task', 2, 'task', 'pending', 'code', 0, 1, '1', '["synthetic-gated"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
