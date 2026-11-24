-- One open, unclaimed task in the case project, closed by a body that names a reason and no
-- session, so the default definition's rule selection decides the close. Its updated_at is the
-- seed's clock reading, inside the run window, so the close's bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('3c8e5a21-6d4f-4b7a-9e02-1f3a5c7e900b', 'a59332de-e85c-5947-82dd-b8ea3efaed44', 'Synthetic sessionless close task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
