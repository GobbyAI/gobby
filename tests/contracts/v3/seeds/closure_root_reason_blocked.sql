-- An open task carrying the root_reason label; the close gives reason wont_fix.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b009a', '607bf0f7-8a79-51f7-94bd-26cb840d0111', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-root_reason"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
