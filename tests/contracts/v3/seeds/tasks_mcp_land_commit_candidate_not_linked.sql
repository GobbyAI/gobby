-- One open code task in the case project that links no commit, so its candidate is not linked.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c31', '2f74de6c-67c1-58cc-b2d9-cb3ee8c93b3a', 'Synthetic landing task', 2, 'task', 'pending', 'code', 0, 1, '1');
