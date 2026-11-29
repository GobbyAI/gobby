-- Three open tasks in the case project chained by blocks edges: the second depends on the
-- first and the third on the second; the tree is read from the middle task.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cb1', '54f10220-091d-52c3-ab69-ca8af9499ba8', 'Synthetic upstream task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cb2', '54f10220-091d-52c3-ab69-ca8af9499ba8', 'Synthetic middle task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cb3', '54f10220-091d-52c3-ab69-ca8af9499ba8', 'Synthetic downstream task', 2, 'task', 'pending', 'code', 0, 3, '3', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cb2', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cb1', 'blocks', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cb3', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cb2', 'blocks', '2026-01-01T00:00:00Z');
