INSERT INTO tasks (
  id, project_id, title, description, priority, task_type, review_status, category,
  review_fail_count, seq_num, path_cache, parent_task_id, claimed_by_session_id, created_at, updated_at
)
VALUES
  ('a42f0522-f299-5fa1-86aa-62b271360001', 'a42f0522-f299-5fa1-86aa-62b27136e463', 'Synthetic original task', 'Synthetic description', 2, 'task', 'pending', 'docs', 0,
   1, '1', NULL, NULL,
   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
