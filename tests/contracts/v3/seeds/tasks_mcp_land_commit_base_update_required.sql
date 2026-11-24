-- One open code task in the case project that links the candidate commit of the diverged history.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c41', 'c33ac7e8-3a2a-56cd-90c7-8b0ee97e9448', 'Synthetic landing task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
