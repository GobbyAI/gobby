-- One open, unclaimed code task in the case project that links the base commit, which the trunk
-- of the case checkout holds; the seeded worker asks to unlink that landed commit.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b7a61', '89a0fe9b-0b92-5ca6-84ea-94a8a6b9cb7c', 'Synthetic landed unlink task', 2, 'task', 'pending', 'code', 0, 1, '1', '["370f771a3f7a"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
