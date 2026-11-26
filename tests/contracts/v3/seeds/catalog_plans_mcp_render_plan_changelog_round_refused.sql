-- Root tasks in the case project.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('bf8abb49-a25d-5c16-a4cb-2c5aa5e06d8e', '53ce1fbf-182f-5ffe-8836-7a1f7ffe6ffd', 'Synthetic plan root', 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
