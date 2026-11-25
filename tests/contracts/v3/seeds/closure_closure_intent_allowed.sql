-- An open task in the case project carrying the closure_intent-other label; its rule asks for a non-explicit intent.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0025', 'c83dfe7e-3882-5422-8026-c1ef585a5026', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-closure_intent-other"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
