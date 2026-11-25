-- A root task in the case project blocked by a chained task (itself blocked by a third task) and by
-- a leaf task with no edges of its own; read with max_depth=1, so the tree stops at the root's
-- blockers.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2201', 'bacf3ef4-13b0-5e70-86e7-10e4a1df2f9e', 'Synthetic root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2202', 'bacf3ef4-13b0-5e70-86e7-10e4a1df2f9e', 'Synthetic chained blocker', 2, 'bug', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2203', 'bacf3ef4-13b0-5e70-86e7-10e4a1df2f9e', 'Synthetic deep blocker', 2, 'chore', 'pending', 'code', 0, 3, '3', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2204', 'bacf3ef4-13b0-5e70-86e7-10e4a1df2f9e', 'Synthetic leaf blocker', 2, 'task', 'pending', 'code', 0, 4, '4', '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2201', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2204', 'blocks', '2026-01-05T00:00:00Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2201', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2202', 'blocks', '2026-01-05T00:00:01Z'),
  ('d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2202', 'd5f2a6c8-3b1e-4c7d-8e90-2b4c6d8e2203', 'blocks', '2026-01-05T00:00:02Z');
