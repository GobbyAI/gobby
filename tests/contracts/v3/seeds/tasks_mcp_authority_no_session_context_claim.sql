-- One open, unclaimed task in the case project; the call names it by id and carries no session.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bf601', '23a6562a-b3a1-5808-9d72-ff9400ff6eb7', 'Synthetic sessionless claim task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
