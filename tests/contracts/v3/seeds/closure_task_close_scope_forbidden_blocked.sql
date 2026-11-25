-- One open, unlabelled bug-type task, outside the noland seat's close scope of task types.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00b8', '04d85aaa-c58f-5d36-8c96-b364498d2b96', 'Synthetic closure refusal task', 2, 'bug', 'pending', 'code', 0, 1, '1', NULL, '[]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
