-- An open parent in the case project carrying the children label, with one open child. The close
-- names no session, so the installed default definition's rule selection decides it.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0005', '3aba411c-35d2-519f-ad7f-0a6ba2cb5221', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-children"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0055', '3aba411c-35d2-519f-ad7f-0a6ba2cb5221', 'Synthetic open child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0005', '[]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
