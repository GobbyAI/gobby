-- One open code task in the case project that links the candidate commit; an earlier seed call
-- sets an unbound landing freeze on the case checkout.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b9d21', '6533234f-3e7d-5aec-ac86-5784ea86b573', 'Synthetic frozen landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
