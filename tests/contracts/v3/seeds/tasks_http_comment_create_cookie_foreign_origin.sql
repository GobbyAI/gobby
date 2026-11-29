-- One open task in the case project with no comment; a comment is posted through a signed-in session
-- cookie on a request that carries a foreign Origin.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000005501', '8f2433cb-8237-5cdb-8842-ae27db99d00e', 'Synthetic foreign origin commented task', 2, 'task', 'pending', 'docs', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
