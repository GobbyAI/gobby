-- One open task #1 in the case project; the case's http seed claims it for the seat.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('5461a99a-969b-5b6e-b78c-1b2427a6bb74', '0f96b704-6ba1-5d64-b4fd-79bb8e24afe6', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
