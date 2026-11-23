-- An open parent task and its open child in the case project.
INSERT INTO tasks (id, project_id, parent_task_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5a91', '72a6b864-8320-59db-b784-e096ae4f945a', NULL, 'Synthetic parent task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5a92', '72a6b864-8320-59db-b784-e096ae4f945a', '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5a91', 'Synthetic child task', 2, 'task', 'pending', 'code', 0, 2, '1.2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
