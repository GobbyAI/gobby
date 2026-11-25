-- An open task carrying the helper_holds_capability label, closed by the closer seat, which
-- holds the land_tasks capability.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b00b4', 'eb61c9f8-f51c-5213-b76b-4dbff56b0c05', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-helper_holds_capability"]', NULL, NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
