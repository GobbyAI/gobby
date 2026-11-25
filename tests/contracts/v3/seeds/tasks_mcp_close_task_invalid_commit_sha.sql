-- One open, unclaimed task in the case project; the seeded closer names a commit that does not
-- resolve in the case checkout.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5d41', '754af415-c107-5a0b-a30a-1e5bca9aaf75', 'Synthetic unresolved commit task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
