-- One open task #1 in the case project; the case's http seed claims it for the seat.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('03b1cea9-d9c8-5553-8731-f315aad0a592', '7debe24e-72c1-5d83-8254-ab0d2cd866ac', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
