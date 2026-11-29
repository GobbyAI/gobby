-- A root task blocked by two tasks and blocking two others in the case project; read with
-- direction=blocking, so only the two blocked tasks come back. Edges are inserted against title order.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2101', 'f23a7f14-f177-5a73-bbed-e0e71a976e57', 'Synthetic root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2102', 'f23a7f14-f177-5a73-bbed-e0e71a976e57', 'Synthetic blocker alpha', 2, 'bug', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2103', 'f23a7f14-f177-5a73-bbed-e0e71a976e57', 'Synthetic blocker beta', 2, 'chore', 'pending', 'code', 0, 3, '3', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2104', 'f23a7f14-f177-5a73-bbed-e0e71a976e57', 'Synthetic blocked delta', 2, 'feature', 'pending', 'code', 0, 4, '4', '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2105', 'f23a7f14-f177-5a73-bbed-e0e71a976e57', 'Synthetic blocked gamma', 2, 'task', 'pending', 'code', 0, 5, '5', '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2101', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2103', 'blocks', '2026-01-06T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2101', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2102', 'blocks', '2026-01-06T00:00:01Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2105', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2101', 'blocks', '2026-01-06T00:00:02Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2104', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2101', 'blocks', '2026-01-06T00:00:03Z');
