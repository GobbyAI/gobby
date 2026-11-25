-- An open task carrying the commit_shas label that links the candidate commit of the
-- candidate history, so the close's commit_shas fact is non-empty.
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, parent_task_id, labels, commits, closed_reason, closed_at, created_at, updated_at)
VALUES
  ('c1050a01-1d2e-4b6a-8c90-5e1f2a3b0080', '23f6fdbb-093d-5caf-8a53-80bfe5e1824e', 'Synthetic closure vector task', 2, 'task', 'pending', 'code', 0, 1, '1', NULL, '["synthetic-commit_shas"]', '["427e27558468"]', NULL, NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
