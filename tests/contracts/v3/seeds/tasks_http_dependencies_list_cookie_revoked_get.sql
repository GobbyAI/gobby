-- A root task blocked by one task in the case project; the revoked session cookie must not read its
-- dependencies.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000000501', '689c083a-c713-55a4-9063-ef0a8de9c413', 'Synthetic revoked cookie root task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c0c0e512-4a1b-4c2d-8e3f-000000000502', '689c083a-c713-55a4-9063-ef0a8de9c413', 'Synthetic revoked cookie blocker', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000000501', 'c0c0e512-4a1b-4c2d-8e3f-000000000502', 'blocks', '2026-01-03T00:00:00Z');
