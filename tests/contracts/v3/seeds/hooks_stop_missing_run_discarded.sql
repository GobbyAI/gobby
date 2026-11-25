-- The hooks_stop_claimed_blocked seed for this case: one open task #1 in the case project,
-- claimed for the seat by the case's http seed.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('102a5444-195d-5433-b0d9-0b05aaf55b9e', 'c66767af-4e53-5ce7-bed9-c07b07ea776c', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
