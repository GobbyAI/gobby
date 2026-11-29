-- One open unclaimed code task (seq 1) of the case project with no linked commit; the autolink
-- history's trunk carries one commit whose subject names this case project's task #1.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa11', 'c6ebd04d-84e0-568f-a98d-9b2b5da72b15', 'Synthetic auto-link task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
