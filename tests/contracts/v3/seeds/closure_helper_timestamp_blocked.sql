-- An open task carrying the helper_timestamp label, created after the rule's literal.
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00a4', '226b6414-df7e-5bfe-804a-1d092708b9de', 'Synthetic closure vector task', NULL, 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-helper_timestamp"]', NULL, NULL, NULL, '2026-07-01T00:00:00Z', '2026-07-01T00:00:00Z');
