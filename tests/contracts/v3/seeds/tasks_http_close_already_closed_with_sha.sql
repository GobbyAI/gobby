-- One closed code task in the case project with no linked commit; the close names the base
-- history's commit. Its timestamps are fixed so the recorded task carries no run-dependent value.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('b4d1e7a0-2c3f-4e5a-8b6c-11a0c0de0002', 'fdc1ddd6-e93f-5745-9274-c763cc2461a3', 'Synthetic closed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', 'done', '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
