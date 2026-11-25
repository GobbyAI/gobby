-- Two open tasks in the case project; the second depends on the first (a blocks edge), so only
-- the second is blocked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5ce1', '1a268f00-98a9-5c48-9d98-7fb676282748', 'Synthetic blocker task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5ce2', '1a268f00-98a9-5c48-9d98-7fb676282748', 'Synthetic blocked task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5ce2', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5ce1', 'blocks', '2026-01-01T00:00:00Z');
