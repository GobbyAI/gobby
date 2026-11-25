-- An open task carrying the subtree_revision-other label; its rule asks for a missing subtree digest.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0035', '695905fa-7704-542e-be9b-3d84a9d8cccf', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-subtree_revision-other"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
