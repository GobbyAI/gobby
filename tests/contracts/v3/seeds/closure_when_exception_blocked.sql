-- One open task in the case project; the seat selects only the rule whose condition raises.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0006', 'b8865aa5-bd43-5a6e-a7d8-218b4f88ca7f', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
