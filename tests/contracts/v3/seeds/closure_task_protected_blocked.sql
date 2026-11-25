-- One open task-type task carrying the protected label, inside the noland seat's close scope;
-- the project policy also names it as a protected subtree root.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00b9', 'b3f40340-0156-53d7-ac5c-c9a55bb11dd1', 'Synthetic closure refusal task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-protected-label"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
