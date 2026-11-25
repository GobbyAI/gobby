-- Two open tasks in the case project joined by one acyclic blocks edge. The check reads every
-- blocks edge of the run database, so the answer holds while no case leaves a cycle behind.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cc1', '829a2518-0cc6-5a08-a7ae-e676923fc6cb', 'Synthetic blocker task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cc2', '829a2518-0cc6-5a08-a7ae-e676923fc6cb', 'Synthetic dependent task', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cc2', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5cc1', 'blocks', '2026-01-01T00:00:00Z');
