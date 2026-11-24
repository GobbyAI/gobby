-- A root task blocked by one task and blocking one other in the case project; its dependencies are
-- read through a signed-in session cookie.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000000401', '6dacad40-48c1-5f35-953d-26435bbad869', 'Synthetic cookie root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000000402', '6dacad40-48c1-5f35-953d-26435bbad869', 'Synthetic cookie blocker', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000000403', '6dacad40-48c1-5f35-953d-26435bbad869', 'Synthetic cookie blocked task', 2, 'task', 'pending', 'code', 0, 3, '3', '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000000401', 'c0c0e512-4a1b-4c2d-8e3f-000000000402', 'blocks', '2026-01-04T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000000403', 'c0c0e512-4a1b-4c2d-8e3f-000000000401', 'blocks', '2026-01-04T00:00:01Z');
