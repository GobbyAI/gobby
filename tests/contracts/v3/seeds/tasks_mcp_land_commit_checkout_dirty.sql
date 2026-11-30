-- One open code task in the case project that links the candidate commit; the main checkout
-- holds an untracked file at the path the candidate adds.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4e11', '892332c6-4dd6-5f46-9a6a-cdbe1304830f', 'Synthetic dirty landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
