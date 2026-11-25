-- One closed, unclaimed task in the case project with no agent run.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5a51', 'ca1aa75d-574b-5a36-b032-22f65dde6101', 'Synthetic closed task', 2, 'task', 'pending', 'code', 0, 1, '1', 'done', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
