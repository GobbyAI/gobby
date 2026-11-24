-- One open task in the aliased peer project, which has a session on this machine; a root case
-- project session whose definition holds coordinate_tasks lists its evidence by peer#1.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc921', '9845486a-7956-56b1-b466-ef1b18b57482', 'Synthetic peer coordinated task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
