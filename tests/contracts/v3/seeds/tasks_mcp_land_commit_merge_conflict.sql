-- One open code task in the case project that links the candidate commit of the conflict
-- history, whose directory meets a file the trunk added at the same path.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4e21', '5d8741e8-133f-55f0-94a0-2a4a548a3ba3', 'Synthetic conflicted landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["260befe4a6d5"]');
