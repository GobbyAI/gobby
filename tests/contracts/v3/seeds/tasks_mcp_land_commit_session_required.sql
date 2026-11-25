-- One open code task in the case project that links the candidate commit; the call carries
-- no session.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b9d41', '6e995881-1baf-5f24-9b86-884b58c19ae6', 'Synthetic landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
