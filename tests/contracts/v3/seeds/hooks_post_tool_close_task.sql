-- One open task #1 in the case project; the case's http seed claims it for the seat, whose
-- post-tool envelope then reports a successful close_task of it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('7e876c26-b472-5da7-a815-a6d592e49485', 'fa464fb6-ac0f-54db-9bda-a97d25656b31', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
