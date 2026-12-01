-- One open code task in the case project that links the candidate commit; the main checkout's
-- git configuration carries a post-merge hook that rewrites the trunk tip after every
-- fast-forward, so each land attempt observes a tip that moved and lacks the candidate.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3ba021', '514b8b96-365c-53c2-a9e4-69d9fce48ed7', 'Synthetic contended land task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
