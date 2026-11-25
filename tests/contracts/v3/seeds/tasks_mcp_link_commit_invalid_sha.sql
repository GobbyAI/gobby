-- One open, unclaimed code task in the case project with no linked commit; the seeded worker
-- names a commit the case checkout cannot resolve.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b7a31', 'e4ea8811-c462-5c22-9bb7-516f33945d92', 'Synthetic unresolved link task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
