-- One open task already in the case project; a second task is created through a signed-in session
-- cookie and takes the next sequence number.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000000601', '7d6cc62e-4be7-5cac-b065-2d08913dbe7d', 'Synthetic existing task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
