-- One open code task in the case project that links the candidate commit; the call names a
-- full SHA that no commit of the case checkout has.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b9d61', '5213a838-0f28-5942-8f18-13da3465cf3c', 'Synthetic landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
