-- A root task blocked by one task and blocking one other in the case project; its dependencies are
-- read through a confined browser cookie.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003501', '07690fce-45a6-5c6e-85d0-5f9824d674d9', 'Synthetic browser root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000003502', '07690fce-45a6-5c6e-85d0-5f9824d674d9', 'Synthetic browser blocker', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000003503', '07690fce-45a6-5c6e-85d0-5f9824d674d9', 'Synthetic browser blocked task', 2, 'task', 'pending', 'code', 0, 3, '3', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000003501', 'c0c0e512-4a1b-4c2d-8e3f-000000003502', 'blocks', '2026-01-04T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000003503', 'c0c0e512-4a1b-4c2d-8e3f-000000003501', 'blocks', '2026-01-04T00:00:01Z');
