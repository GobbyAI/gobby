-- Two open tasks in the case project; the second depends on the first (a blocks edge), which is
-- removed.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c81', '14123746-66fe-5ed0-80c2-d6f81ac33db5', 'Synthetic blocker task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c82', '14123746-66fe-5ed0-80c2-d6f81ac33db5', 'Synthetic dependent task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c82', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5c81', 'blocks', '2026-01-01T00:00:00Z');
