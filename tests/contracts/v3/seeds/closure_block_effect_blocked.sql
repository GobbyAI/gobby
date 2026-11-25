-- One open priority 1 task in the case project carrying the block-effect label, so the rule's
-- predicate holds and its block effect applies.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0007', '3e312411-94d0-5d2a-8e0d-c7c76103702b', 'Synthetic closure vector task', 1, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-block_effect"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
