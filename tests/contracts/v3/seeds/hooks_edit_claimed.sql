-- One open task #1 in the case project; the case's http seed claims it for the seat before
-- the seat's Edit is reported.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('9cd8b44d-4160-50ee-8054-b6ca093a5bd1', '369c8303-21b5-5b0a-9da9-f0049ee4a15a', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
