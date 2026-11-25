-- One open code task in the case project that links the candidate commit; the calling seat
-- holds the land_tasks capability with a land scope that covers only docs tasks.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, commits)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3ba041', 'a0cfb15c-2ee7-5c35-a311-27112214d257', 'Synthetic out-of-scope land task', 2, 'task', 'pending', 'code', 0, 1, '1', '["427e27558468"]');
