-- One open, unclaimed task in the case project, closed with no request body through a signed-in
-- session cookie. Its updated_at is the seed's clock reading, inside the run window, so the close's
-- bump is ranked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('c0c0e512-4a1b-4c2d-8e3f-000000002601', 'a537becd-5ca6-568f-94a7-fd346f54260f', 'Synthetic cookie closed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', now());
