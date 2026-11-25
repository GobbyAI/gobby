-- Two open tasks in the case project; the second already depends on the first (a blocks edge),
-- and the first is asked to depend on the second, which would close a cycle.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c71', '05fefa36-1296-5035-82a1-5ecb07459c23', 'Synthetic upstream task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c72', '05fefa36-1296-5035-82a1-5ecb07459c23', 'Synthetic downstream task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c72', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c71', 'blocks', '2026-01-01T00:00:00Z');
