-- One open task in the case project, so the project the reindex names holds a task. The case
-- runs on its own daemon: the reindex reports a count over the whole tasks table, which on a
-- shared daemon would include every earlier case's rows.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b6a41', '116223f2-cf21-55d1-9499-3d0a69f115d3', 'Synthetic indexed task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
