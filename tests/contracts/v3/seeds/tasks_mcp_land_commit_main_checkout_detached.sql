-- One open code task in the case project that links the candidate commit; the main checkout's
-- HEAD names the trunk base commit instead of a branch.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b9d31', 'd256e9ee-ea24-5db9-b034-c4c32791288a', 'Synthetic detached landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
