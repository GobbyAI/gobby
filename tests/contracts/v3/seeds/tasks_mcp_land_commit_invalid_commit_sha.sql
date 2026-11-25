-- One open code task in the case project that links the candidate commit; the call names a
-- commit that is not a full SHA.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b9d51', 'bc63a4bd-a31e-52f4-862a-af99b30e4150', 'Synthetic landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
