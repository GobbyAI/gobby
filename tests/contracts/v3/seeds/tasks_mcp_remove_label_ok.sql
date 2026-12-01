-- One open, unclaimed task in the case project carrying one ordinary label.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, labels, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b5ac1', 'b8801b58-2336-5172-9431-34b2e2627cc4', 'Synthetic labelled task', 2, 'task', 'pending', 'code', 0, 1, '1', '["synthetic-label"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
