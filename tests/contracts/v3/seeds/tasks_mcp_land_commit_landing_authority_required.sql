-- One open code task in the case project that links the candidate commit; the calling seat
-- holds no landing capability.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b9d11', '71f243d8-6d8c-59f6-9fc9-ab7f6359b72c', 'Synthetic landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
