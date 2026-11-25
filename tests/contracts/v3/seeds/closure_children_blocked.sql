-- An open parent in the case project carrying the children label, with one open child.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0009', 'd170a136-5283-5aaf-8436-0482f8ec9f94', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-children"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0059', 'd170a136-5283-5aaf-8436-0482f8ec9f94', 'Synthetic open child', 2, 'task', 'pending', 'code', 0, 2, '1.2', 'c1050a01-1d2e-4b6a-8c90-5e1f2a3b0009', '[]', NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z');
