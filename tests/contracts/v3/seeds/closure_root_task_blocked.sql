-- An open bug-type task carrying the root_task label.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0098', '7a7403d0-d795-5fc3-9769-0f6a9241e696', 'Synthetic closure vector task', 2, 'bug', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-root_task"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
