-- One open task in the case project with no comment; a comment is posted through a signed-in session
-- cookie.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000001201', '0b9c287a-ed2b-561a-b0e7-1f02c84cbca3', 'Synthetic cookie commented task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
