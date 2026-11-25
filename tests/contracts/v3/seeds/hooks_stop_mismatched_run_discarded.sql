-- The hooks_stop_claimed_blocked seed for this case: one open task #1 in the case project,
-- claimed for the seat by the case's http seed.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, created_at, updated_at)
VALUES
  ('28c2f335-bdef-5a25-bb1e-22c82b55804f', 'a367c6c3-4e3e-5d52-971b-1b596ccfd8de', 'Synthetic claimed task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
